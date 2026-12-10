//! The plugin main thread's loop on Windows: a Win32 message loop.
//!
//! Plugin editors are child windows of this thread, so their messages (and
//! those of the plugins' own timers, popups and dialogs) are dispatched here.
//! Jobs and services (`driven.rs`) run from the window procedure of a hidden
//! message-only window: a job posts [`WAKE`] to it and a timer ticks it, so
//! they keep running inside nested message loops.

use std::sync::mpsc::{Receiver, SyncSender};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows_sys::Win32::UI::WindowsAndMessaging::{
	CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, HWND_MESSAGE, MSG,
	MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, PostMessageW,
	QS_ALLINPUT, RegisterClassExW, SetTimer, TranslateMessage, WM_APP, WM_QUIT, WM_TIMER,
	WNDCLASSEXW,
};
use windows_sys::core::{PCWSTR, w};

use super::driven::{tick, until_due};
use super::{CALLBACK_POLL, Job};

const CLASS_NAME: PCWSTR = w!("CadenzaPluginMainThread");

/// Posted to the message-only window when a job was queued.
const WAKE: u32 = WM_APP + 1;

/// Id of the timer that keeps services running inside nested message loops.
const TICK_TIMER: usize = 1;

/// Wakes the plugin main thread from any thread.
pub(super) struct Waker(isize);

impl Waker {
	pub fn wake(&self) {
		if self.0 != 0 {
			// SAFETY: posting to a window is thread-safe; a dead window or a
			// full queue only fails the call (the loop still ticks on time).
			unsafe { PostMessageW(self.0 as HWND, WAKE, 0, 0) };
		}
	}
}

unsafe extern "system" fn pump_proc(
	hwnd: HWND,
	msg: u32,
	wparam: WPARAM,
	lparam: LPARAM,
) -> LRESULT {
	match msg {
		WAKE => {
			tick();
			0
		}
		WM_TIMER if wparam == TICK_TIMER => {
			if until_due().is_zero() {
				tick();
			}
			0
		}
		// SAFETY: forwarding the message we were given.
		_ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
	}
}

/// The hidden window jobs are posted to; null when it cannot be created (the
/// loop then only notices jobs at its periodic round).
fn create_pump_window() -> HWND {
	// SAFETY: registering a class with static strings and creating a
	// message-only window of it on this thread.
	unsafe {
		let instance = GetModuleHandleW(std::ptr::null());
		let class = WNDCLASSEXW {
			cbSize: size_of::<WNDCLASSEXW>() as u32,
			style: 0,
			lpfnWndProc: Some(pump_proc),
			cbClsExtra: 0,
			cbWndExtra: 0,
			hInstance: instance,
			hIcon: std::ptr::null_mut(),
			hCursor: std::ptr::null_mut(),
			hbrBackground: std::ptr::null_mut(),
			lpszMenuName: std::ptr::null(),
			lpszClassName: CLASS_NAME,
			hIconSm: std::ptr::null_mut(),
		};
		RegisterClassExW(&class);
		CreateWindowExW(
			0,
			CLASS_NAME,
			std::ptr::null(),
			0,
			0,
			0,
			0,
			0,
			HWND_MESSAGE,
			std::ptr::null_mut(),
			instance,
			std::ptr::null(),
		)
	}
}

/// The body of the plugin main thread. Sends the [`Waker`] through `ready`
/// once jobs can be posted.
pub(super) fn run(rx: Receiver<Job>, ready: SyncSender<Waker>) {
	// Plugin editors expect a host thread set up for OLE (drag and drop,
	// clipboard), as a GUI thread usually is.
	// SAFETY: paired with `OleUninitialize` below, on this thread.
	let ole = unsafe { OleInitialize(std::ptr::null()) } >= 0;
	let pump = create_pump_window();
	super::driven::install(rx);
	if !pump.is_null() {
		// SAFETY: a timer on our own window, delivered as `WM_TIMER`.
		unsafe { SetTimer(pump, TICK_TIMER, CALLBACK_POLL.as_millis() as u32, None) };
	}
	let _ = ready.send(Waker(pump as isize));
	drop(ready);

	loop {
		let wait = until_due();
		if wait.is_zero() {
			if !tick() {
				break;
			}
		} else {
			let ms = wait
				.as_micros()
				.div_ceil(1000)
				.min(u128::from(u32::MAX / 2)) as u32;
			// SAFETY: waits on this thread's message queue only (no handles).
			unsafe {
				MsgWaitForMultipleObjectsEx(
					0,
					std::ptr::null(),
					ms,
					QS_ALLINPUT,
					MWMO_INPUTAVAILABLE,
				)
			};
		}
		// SAFETY: a plain message pump on this thread's queue.
		unsafe {
			let mut msg: MSG = std::mem::zeroed();
			while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
				// A plugin posting a quit message must not end the host's loop.
				if msg.message == WM_QUIT {
					continue;
				}
				TranslateMessage(&msg);
				DispatchMessageW(&msg);
			}
		}
	}

	// Plugins go before their thread's OLE state.
	super::driven::uninstall();
	// SAFETY: our own window, then the OLE state initialized above.
	unsafe {
		if !pump.is_null() {
			DestroyWindow(pump);
		}
		if ole {
			OleUninitialize();
		}
	}
}
