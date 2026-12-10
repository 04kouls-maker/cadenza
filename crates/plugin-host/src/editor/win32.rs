//! Top-level Win32 windows that plugin editors embed into.
//!
//! Plugin GUIs on Windows are child windows of an `HWND` the host provides
//! (CLAP `win32` API, VST3 `HWND`). Each editor gets its own top-level window
//! with the system's caption (title, close button, drag to move), so unlike
//! X11 there is no host-drawn strip: the plugin's view is the whole client
//! area and the window *is* the content window. Sizes are physical pixels.
//!
//! The windows belong to the plugin main thread, whose message loop
//! (`main_thread::win32`) dispatches their messages. [`window_proc`] never
//! calls into a plugin: it can run while a plugin call is on the stack (a
//! plugin's modal loop, `SetWindowPos` sending `WM_SIZE` synchronously), so
//! it only queues [`WindowEvent`]s, which the next service round handles.
//!
//! The windows have no owner. The app's window lives on another thread, and
//! owning across threads attaches their input queues: activating an editor
//! would then send messages to the UI thread, which may be blocked waiting
//! for this very thread.

use std::cell::RefCell;
use std::collections::HashMap;

use windows_sys::Win32::Foundation::{
	ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
	BLACK_BRUSH, GetMonitorInfoW, GetStockObject, HMONITOR, MONITOR_DEFAULTTONEAREST,
	MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromPoint,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{
	AdjustWindowRectExForDpi, GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
	CreateWindowExW, DefWindowProcW, DestroyWindow, FindWindowW, GWL_EXSTYLE, GWL_STYLE,
	GetClientRect, GetCursorPos, GetWindowLongW, GetWindowRect, IDC_ARROW, IsWindow, LoadCursorW,
	MINMAXINFO, RegisterClassExW, SIZE_MINIMIZED, SW_HIDE, SW_SHOWNORMAL, SWP_FRAMECHANGED,
	SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetForegroundWindow, SetWindowLongW,
	SetWindowPos, SetWindowTextW, ShowWindow, USER_DEFAULT_SCREEN_DPI, WM_CLOSE, WM_DESTROY,
	WM_DPICHANGED, WM_EXITSIZEMOVE, WM_GETMINMAXINFO, WM_SIZE, WNDCLASSEXW, WS_CAPTION,
	WS_CLIPCHILDREN, WS_MINIMIZEBOX, WS_SYSMENU, WS_THICKFRAME,
};
use windows_sys::core::{PCWSTR, w};

use super::WindowEvent;

/// An `HWND` of ours, as a plain (hashable, `Send`) value.
pub(crate) type Window = super::WindowId;

const CLASS_NAME: PCWSTR = w!("CadenzaPluginEditor");

/// Largest client size handed to Windows.
const MAX_DIM: u32 = 16_384;

thread_local! {
	/// Our live windows and the plugin id each one was opened for. A window
	/// leaves this map before we destroy it, so `WM_DESTROY` can tell.
	static WINDOWS: RefCell<HashMap<Window, String>> = RefCell::new(HashMap::new());
	/// What [`window_proc`] saw since the last [`Display::events`].
	static EVENTS: RefCell<Vec<(Window, WindowEvent)>> = const { RefCell::new(Vec::new()) };
}

fn queue(window: Window, event: WindowEvent) {
	let _ = EVENTS.try_with(|events| {
		let mut events = events.borrow_mut();
		// A drag sends a size per mouse move: only the latest matters.
		if let (WindowEvent::Resized { .. }, Some((w, last @ WindowEvent::Resized { .. }))) =
			(event, events.last_mut())
			&& *w == window
		{
			*last = event;
			return;
		}
		events.push((window, event));
	});
}

fn wide(s: &str) -> Vec<u16> {
	s.encode_utf16()
		.filter(|&c| c != 0)
		.chain(std::iter::once(0))
		.collect()
}

fn scale_of_dpi(dpi: u32) -> f64 {
	if dpi == 0 {
		1.0
	} else {
		f64::from(dpi) / f64::from(USER_DEFAULT_SCREEN_DPI)
	}
}

fn window_style(resizable: bool) -> u32 {
	// No maximize box: a plugin limits its size itself, and a maximized
	// window cannot follow the size it settles on.
	let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
	if resizable {
		style | WS_THICKFRAME
	} else {
		style
	}
}

/// The outer window size whose client area is `width` x `height`.
fn outer_size(width: u32, height: u32, style: u32, ex_style: u32, dpi: u32) -> (i32, i32) {
	let mut rect = RECT {
		left: 0,
		top: 0,
		right: width.clamp(1, MAX_DIM) as i32,
		bottom: height.clamp(1, MAX_DIM) as i32,
	};
	// SAFETY: valid in/out rect.
	unsafe { AdjustWindowRectExForDpi(&mut rect, style, 0, ex_style, dpi) };
	(rect.right - rect.left, rect.bottom - rect.top)
}

fn monitor_dpi(monitor: HMONITOR) -> u32 {
	let (mut x, mut y) = (0u32, 0u32);
	// SAFETY: valid out-parameters; a failure leaves the default below.
	let ok = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y) } >= 0;
	if ok && x != 0 {
		x
	} else {
		USER_DEFAULT_SCREEN_DPI
	}
}

/// The work area (desktop minus taskbar) of `monitor`.
fn work_area(monitor: HMONITOR) -> Option<RECT> {
	let mut info = MONITORINFO {
		cbSize: size_of::<MONITORINFO>() as u32,
		rcMonitor: RECT::default(),
		rcWork: RECT::default(),
		dwFlags: 0,
	};
	// SAFETY: `info` is a valid MONITORINFO with its size set.
	(unsafe { GetMonitorInfoW(monitor, &mut info) } != 0).then_some(info.rcWork)
}

/// Where a new window for `plugin_id` goes: the monitor and, when the
/// position remembered this session is still on a monitor, that position
/// (otherwise the window is centered on the monitor under the pointer).
fn placement(plugin_id: &str) -> (HMONITOR, Option<(i32, i32)>) {
	if let Some((x, y)) = super::remembered_position(plugin_id) {
		// SAFETY: plain query.
		let monitor = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONULL) };
		if !monitor.is_null() {
			return (monitor, Some((x, y)));
		}
	}
	let mut pointer = POINT { x: 0, y: 0 };
	// SAFETY: valid out-parameter; the origin (primary monitor) on failure.
	unsafe { GetCursorPos(&mut pointer) };
	// SAFETY: plain query; "nearest" always yields a monitor.
	(
		unsafe { MonitorFromPoint(pointer, MONITOR_DEFAULTTONEAREST) },
		None,
	)
}

unsafe extern "system" fn window_proc(
	hwnd: HWND,
	msg: u32,
	wparam: WPARAM,
	lparam: LPARAM,
) -> LRESULT {
	let window = hwnd as Window;
	match msg {
		WM_CLOSE => {
			queue(window, WindowEvent::CloseRequested);
			0
		}
		WM_SIZE => {
			if wparam as u32 != SIZE_MINIMIZED {
				queue(
					window,
					WindowEvent::Resized {
						width: (lparam as usize & 0xffff) as u32,
						height: ((lparam as usize >> 16) & 0xffff) as u32,
					},
				);
			}
			0
		}
		WM_DPICHANGED => {
			// The suggested rectangle is not applied: the plugin decides its
			// size at the new scale (or keeps it when it does not scale).
			queue(
				window,
				WindowEvent::ScaleChanged {
					scale: scale_of_dpi(((wparam >> 16) & 0xffff) as u32),
				},
			);
			0
		}
		WM_EXITSIZEMOVE => {
			let mut rect = RECT::default();
			// SAFETY: our own live window and a valid out-parameter.
			if unsafe { GetWindowRect(hwnd, &mut rect) } != 0 {
				let id = WINDOWS
					.try_with(|w| w.borrow().get(&window).cloned())
					.ok()
					.flatten();
				if let Some(id) = id {
					super::remember_position(&id, (rect.left, rect.top));
				}
			}
			0
		}
		WM_GETMINMAXINFO => {
			// SAFETY: forwarding the message we were given.
			let result = unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
			// The default limit is the desktop size; a larger plugin editor
			// would otherwise be cut off instead of merely reaching off screen.
			// SAFETY: for this message `lparam` points to a MINMAXINFO.
			if let Some(info) = unsafe { (lparam as *mut MINMAXINFO).as_mut() } {
				info.ptMaxTrackSize = POINT {
					x: i32::from(i16::MAX),
					y: i32::from(i16::MAX),
				};
			}
			result
		}
		WM_DESTROY => {
			let ours = WINDOWS
				.try_with(|w| w.borrow_mut().remove(&window).is_some())
				.unwrap_or(false);
			if ours {
				queue(window, WindowEvent::Destroyed);
			}
			0
		}
		// SAFETY: forwarding the message we were given.
		_ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
	}
}

/// What a plugin embeds into: the `HWND` of the editor window itself.
pub(crate) type Content = Window;

/// A newly created editor window. Its client area is the plugin's content
/// area, so [`Display::content_window`] returns the same handle.
pub(crate) struct EditorWindow {
	pub top: Window,
}

/// The editor windows of the plugin main thread (the counterpart of the X11
/// connection; every method must be called on that thread).
pub(crate) struct Display {
	instance: windows_sys::Win32::Foundation::HINSTANCE,
}

impl Display {
	/// Registers the editor window class.
	pub fn connect() -> Result<Self, String> {
		// SAFETY: plain queries; a null module name means this executable.
		let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
		let class = WNDCLASSEXW {
			cbSize: size_of::<WNDCLASSEXW>() as u32,
			style: 0,
			lpfnWndProc: Some(window_proc),
			cbClsExtra: 0,
			cbWndExtra: 0,
			hInstance: instance,
			hIcon: std::ptr::null_mut(),
			// SAFETY: a system cursor.
			hCursor: unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) },
			// SAFETY: a stock object, never freed.
			hbrBackground: unsafe { GetStockObject(BLACK_BRUSH) },
			lpszMenuName: std::ptr::null(),
			lpszClassName: CLASS_NAME,
			hIconSm: std::ptr::null_mut(),
		};
		// SAFETY: `class` is fully initialized and its strings are static.
		if unsafe { RegisterClassExW(&class) } == 0
			&& unsafe { GetLastError() } != ERROR_CLASS_ALREADY_EXISTS
		{
			return Err(format!(
				"cannot register the editor window class: {}",
				std::io::Error::last_os_error()
			));
		}
		Ok(Self { instance })
	}

	/// The scale factor (1.0 = 96 dpi) of the monitor a new editor window of
	/// `plugin_id` opens on, for the plugin to size its view with.
	pub fn scale_for(&self, plugin_id: &str) -> f64 {
		scale_of_dpi(monitor_dpi(placement(plugin_id).0))
	}

	/// Creates (hidden) a top-level window whose client area is `width` x
	/// `height`; `plugin_id` keys the remembered position for this session.
	pub fn create_window(
		&self,
		title: &str,
		plugin_id: &str,
		width: u32,
		height: u32,
		resizable: bool,
	) -> Result<EditorWindow, String> {
		let style = window_style(resizable);
		let (monitor, remembered) = placement(plugin_id);
		let (outer_w, outer_h) = outer_size(width, height, style, 0, monitor_dpi(monitor));
		let (x, y) = remembered.unwrap_or_else(|| {
			work_area(monitor).map_or((0, 0), |area| {
				// Never above or left of the work area: the caption must stay
				// reachable when the editor is larger than the monitor.
				(
					area.left + ((area.right - area.left - outer_w) / 2).max(0),
					area.top + ((area.bottom - area.top - outer_h) / 2).max(0),
				)
			})
		});
		let title = wide(title);
		// SAFETY: the class is registered, the strings are NUL-terminated and
		// outlive the call.
		let hwnd = unsafe {
			CreateWindowExW(
				0,
				CLASS_NAME,
				title.as_ptr(),
				style,
				x,
				y,
				outer_w,
				outer_h,
				std::ptr::null_mut(),
				std::ptr::null_mut(),
				self.instance,
				std::ptr::null(),
			)
		};
		if hwnd.is_null() {
			return Err(format!(
				"cannot create the editor window: {}",
				std::io::Error::last_os_error()
			));
		}
		let window = hwnd as Window;
		WINDOWS.with(|w| w.borrow_mut().insert(window, plugin_id.to_string()));
		// The frame was sized for the monitor's dpi; the window knows its own.
		self.resize(window, width, height);
		Ok(EditorWindow { top: window })
	}

	/// The window a plugin embeds its view into: `top` itself, while it lives.
	pub fn content_window(&self, top: Window) -> Option<Window> {
		// SAFETY: plain query on any handle value.
		(unsafe { IsWindow(top as HWND) } != 0).then_some(top)
	}

	pub fn set_title(&self, window: Window, title: &str) {
		let title = wide(title);
		// SAFETY: NUL-terminated string that outlives the call.
		unsafe { SetWindowTextW(window as HWND, title.as_ptr()) };
	}

	/// Whether the user can resize the window (a sizing border or a fixed
	/// frame). `width`/`height`: the content size, which is kept.
	pub fn set_size_hints(&self, window: Window, width: u32, height: u32, resizable: bool) {
		let hwnd = window as HWND;
		// SAFETY: plain queries and updates of our own window.
		unsafe {
			let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
			let wanted = if resizable {
				style | WS_THICKFRAME
			} else {
				style & !WS_THICKFRAME
			};
			if wanted == style {
				return;
			}
			SetWindowLongW(hwnd, GWL_STYLE, wanted as i32);
			SetWindowPos(
				hwnd,
				std::ptr::null_mut(),
				0,
				0,
				0,
				0,
				SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
			);
		}
		// The two frames differ in thickness.
		self.resize(window, width, height);
	}

	/// Resizes the window so its client area becomes `width` x `height`.
	pub fn resize(&self, window: Window, width: u32, height: u32) {
		let hwnd = window as HWND;
		// SAFETY: plain queries and a resize of our own window.
		unsafe {
			let dpi = GetDpiForWindow(hwnd);
			if dpi == 0 {
				return;
			}
			let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
			let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
			let (outer_w, outer_h) = outer_size(width, height, style, ex_style, dpi);
			SetWindowPos(
				hwnd,
				std::ptr::null_mut(),
				0,
				0,
				outer_w,
				outer_h,
				SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
			);
		}
	}

	/// Shows the window (restoring it when minimized) and brings it forward.
	pub fn show(&self, window: Window) {
		// SAFETY: plain calls on our own window.
		unsafe {
			ShowWindow(window as HWND, SW_SHOWNORMAL);
			SetForegroundWindow(window as HWND);
		}
	}

	pub fn hide(&self, window: Window) {
		// SAFETY: plain call on our own window.
		unsafe { ShowWindow(window as HWND, SW_HIDE) };
	}

	pub fn destroy(&self, window: Window) {
		let ours = WINDOWS.with(|w| w.borrow_mut().remove(&window).is_some());
		EVENTS.with(|e| e.borrow_mut().retain(|(w, _)| *w != window));
		if ours {
			// SAFETY: a window this thread created.
			unsafe { DestroyWindow(window as HWND) };
		}
	}

	/// Window events queued since the last call. Never fails here (`Result`
	/// for parity with the X11 connection, which can break).
	pub fn events(&self) -> Result<Vec<(Window, WindowEvent)>, String> {
		Ok(EVENTS.with(|e| std::mem::take(&mut *e.borrow_mut())))
	}
}

/// The client size of the editor window titled exactly `title`, if one
/// exists. For tests and diagnostics.
pub fn find_window_titled(title: &str) -> Result<Option<(u32, u32)>, String> {
	let title = wide(title);
	// SAFETY: NUL-terminated strings that outlive the call.
	let hwnd = unsafe { FindWindowW(CLASS_NAME, title.as_ptr()) };
	if hwnd.is_null() {
		return Ok(None);
	}
	let mut rect = RECT::default();
	// SAFETY: valid out-parameter; the window may vanish meanwhile.
	if unsafe { GetClientRect(hwnd, &mut rect) } == 0 {
		return Ok(None);
	}
	Ok(Some((
		(rect.right - rect.left).max(0) as u32,
		(rect.bottom - rect.top).max(0) as u32,
	)))
}
