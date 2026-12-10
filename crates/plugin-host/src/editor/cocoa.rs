//! Top-level AppKit windows that plugin editors embed into.
//!
//! Plugin GUIs on macOS are `NSView`s added to a parent view the host
//! provides (CLAP `cocoa` API, VST3 `NSView`). Each editor gets its own
//! titled window; the parent handed to the plugin is the window's plain
//! content view, and sizes are points (macOS scales by itself).
//!
//! AppKit only works on the main thread of its process, so this layer exists
//! where the plugin main thread *is* that thread: the sandbox child
//! (`main_thread/macos.rs`). [`Display::connect`] fails anywhere else, which
//! is how in-process hosting reports that it has no editors on macOS.
//!
//! The first editor starts AppKit: an `NSApplication` without a Dock icon,
//! with a minimal menu so the standard shortcuts reach text fields, whose
//! loop then replaces the plain run loop of the thread.
//!
//! The window delegate never calls into a plugin: its methods can run while
//! a plugin call is on the stack (a plugin's modal loop, `setFrame:` sending
//! `windowDidResize:` synchronously), so they only queue [`WindowEvent`]s,
//! which the next service round handles. For the same reason nothing here
//! calls AppKit while holding a borrow of [`WINDOWS`].

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
	NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate,
	NSApplicationTerminateReply, NSBackingStoreType, NSEvent, NSMenu, NSMenuItem, NSResponder,
	NSScreen, NSWindow, NSWindowButton, NSWindowCollectionBehavior, NSWindowDelegate,
	NSWindowStyleMask, NSWindowTabbingMode,
};
use objc2_core_foundation::{CFRunLoop, kCFRunLoopDefaultMode};
use objc2_foundation::{
	NSActivityOptions, NSNotification, NSObject, NSObjectProtocol, NSPoint, NSProcessInfo, NSRect,
	NSSize, NSString,
};

use super::WindowEvent;

pub(crate) type Window = super::WindowId;

/// What a plugin embeds into: the `NSView*` of a window's content view.
pub(crate) type Content = *mut c_void;

const NOT_MAIN_THREAD: &str = "plugin editor windows on macOS need sandboxed plugin hosting: a plugin's window must live on \
	 the main thread of its process, which Cadenza gives to the plugin only in its sandbox \
	 process. Remove CADENZA_PLUGIN_HOSTING=in-process (or the --in-process-plugins flag) and \
	 make sure the cadenza-plugin-sandbox executable is installed, or use the generic parameter \
	 controls instead";

/// Set once AppKit is set up in this process and its loop is to run.
static APP_WANTED: AtomicBool = AtomicBool::new(false);

struct Entry {
	window: Retained<EditorNsWindow>,
	/// The window only holds its delegate weakly.
	_delegate: Retained<WindowDelegate>,
	plugin_id: String,
	title: String,
}

thread_local! {
	/// Our live windows by id.
	static WINDOWS: RefCell<HashMap<Window, Entry>> = RefCell::new(HashMap::new());
	/// What the window delegates saw since the last [`Display::events`].
	static EVENTS: RefCell<Vec<(Window, WindowEvent)>> = const { RefCell::new(Vec::new()) };
	static NEXT_ID: Cell<Window> = const { Cell::new(1) };
	/// [`start_app`] ran (or is running) on this thread.
	static APP_STARTED: Cell<bool> = const { Cell::new(false) };
	/// An activation asked for before the application loop was running.
	static ACTIVATE_PENDING: Cell<bool> = const { Cell::new(false) };
	/// The application only holds its delegate weakly.
	static APP_DELEGATE: RefCell<Option<Retained<AppDelegate>>> = const { RefCell::new(None) };
	/// The token of the activity that keeps App Nap away, for the life of
	/// the process.
	static ACTIVITY: RefCell<Option<Retained<ProtocolObject<dyn NSObjectProtocol>>>> =
		const { RefCell::new(None) };
}

fn queue(window: Window, event: WindowEvent) {
	EVENTS.with(|events| {
		let mut events = events.borrow_mut();
		// A drag reports every step: only the last size matters.
		if let WindowEvent::Resized { .. } = event
			&& let Some((w, WindowEvent::Resized { .. })) = events.last()
			&& *w == window
		{
			events.pop();
		}
		events.push((window, event));
	});
}

/// The window `id`, without keeping [`WINDOWS`] borrowed.
fn window(id: Window) -> Option<Retained<EditorNsWindow>> {
	WINDOWS.with(|w| w.borrow().get(&id).map(|e| e.window.clone()))
}

fn content_size(window: &NSWindow) -> (u32, u32) {
	let size = window.contentRectForFrameRect(window.frame()).size;
	(
		size.width.round().clamp(0.0, 16_384.0) as u32,
		size.height.round().clamp(0.0, 16_384.0) as u32,
	)
}

/// Top-left corner of a window in screen coordinates (y grows upwards).
fn top_left(window: &NSWindow) -> (i32, i32) {
	let frame = window.frame();
	(
		frame.origin.x.round() as i32,
		(frame.origin.y + frame.size.height).round() as i32,
	)
}

struct WindowIvars {
	id: Window,
}

define_class!(
	// SAFETY:
	// - `NSWindow` may be subclassed; the overrides keep its contract.
	// - `EditorNsWindow` does not implement `Drop`.
	#[unsafe(super(NSWindow, NSResponder, NSObject))]
	#[thread_kind = MainThreadOnly]
	#[ivars = WindowIvars]
	struct EditorNsWindow;

	impl EditorNsWindow {
		// Window > Close (Cmd-W). AppKit's own version asks the delegate and
		// plays the alert sound when that answers no, which ours always does
		// (the editor is closed by its owner): ask for the close directly.
		#[unsafe(method(performClose:))]
		fn perform_close(&self, _sender: Option<&AnyObject>) {
			queue(self.ivars().id, WindowEvent::CloseRequested);
		}

		// AppKit keeps windows on the screen by moving *and shrinking* them. The
		// move is welcome; the size is the plugin's: a view that insists on
		// being larger than the screen would otherwise be renegotiated with on
		// every round.
		#[unsafe(method(constrainFrameRect:toScreen:))]
		fn constrain_frame(&self, rect: NSRect, screen: Option<&NSScreen>) -> NSRect {
			// SAFETY: the superclass method with its own signature.
			let fixed: NSRect =
				unsafe { msg_send![super(self), constrainFrameRect: rect, toScreen: screen] };
			let top = fixed.origin.y + fixed.size.height;
			NSRect::new(
				NSPoint::new(fixed.origin.x, top - rect.size.height),
				rect.size,
			)
		}
	}
);

struct DelegateIvars {
	id: Window,
}

define_class!(
	// SAFETY:
	// - `NSObject` has no subclassing requirements.
	// - `WindowDelegate` does not implement `Drop`.
	#[unsafe(super = NSObject)]
	#[thread_kind = MainThreadOnly]
	#[ivars = DelegateIvars]
	struct WindowDelegate;

	// SAFETY: `NSObjectProtocol` has no safety requirements.
	unsafe impl NSObjectProtocol for WindowDelegate {}

	// SAFETY: the methods have the signatures of the protocol.
	unsafe impl NSWindowDelegate for WindowDelegate {
		#[unsafe(method(windowShouldClose:))]
		fn should_close(&self, _sender: &NSWindow) -> bool {
			// The editor is closed by its owner, once the plugin let go.
			queue(self.ivars().id, WindowEvent::CloseRequested);
			false
		}

		#[unsafe(method(windowDidResize:))]
		fn did_resize(&self, _notification: &NSNotification) {
			let id = self.ivars().id;
			if let Some(window) = window(id) {
				let (width, height) = content_size(&window);
				queue(id, WindowEvent::Resized { width, height });
			}
		}

		#[unsafe(method(windowDidMove:))]
		fn did_move(&self, _notification: &NSNotification) {
			let id = self.ivars().id;
			let Some(window) = window(id) else {
				return;
			};
			let position = top_left(&window);
			let plugin_id = WINDOWS.with(|w| w.borrow().get(&id).map(|e| e.plugin_id.clone()));
			if let Some(plugin_id) = plugin_id {
				super::remember_position(&plugin_id, position);
			}
		}

		// No zoom (the green button, a double click on the title bar): a
		// plugin's view is not made for the size of the screen.
		#[unsafe(method(windowShouldZoom:toFrame:))]
		fn should_zoom(&self, _window: &NSWindow, _frame: NSRect) -> bool {
			false
		}
	}
);

impl WindowDelegate {
	fn new(mtm: MainThreadMarker, id: Window) -> Retained<Self> {
		let this = Self::alloc(mtm).set_ivars(DelegateIvars { id });
		// SAFETY: `NSObject`'s `init`.
		unsafe { msg_send![super(this), init] }
	}
}

define_class!(
	// SAFETY:
	// - `NSObject` has no subclassing requirements.
	// - `AppDelegate` does not implement `Drop`.
	#[unsafe(super = NSObject)]
	#[thread_kind = MainThreadOnly]
	struct AppDelegate;

	// SAFETY: `NSObjectProtocol` has no safety requirements.
	unsafe impl NSObjectProtocol for AppDelegate {}

	// SAFETY: the method has the signature of the protocol.
	unsafe impl NSApplicationDelegate for AppDelegate {
		// A quit request (logout, shutdown, a plugin calling `terminate:`)
		// would end in `exit()`, which runs the plugins' static destructors
		// under the live audio thread. Leave the way the sandbox always does.
		#[unsafe(method(applicationShouldTerminate:))]
		fn should_terminate(&self, _sender: &NSApplication) -> NSApplicationTerminateReply {
			// SAFETY: `_exit` never returns and is always safe to call.
			unsafe { libc::_exit(crate::sandbox::EXIT_QUIT_REQUESTED) }
		}
	}
);

impl AppDelegate {
	fn new(mtm: MainThreadMarker) -> Retained<Self> {
		let this = Self::alloc(mtm).set_ivars(());
		// SAFETY: `NSObject`'s `init`.
		unsafe { msg_send![super(this), init] }
	}
}

fn menu_item(mtm: MainThreadMarker, title: &str, action: Sel, key: &str) -> Retained<NSMenuItem> {
	// SAFETY: a standard responder-chain selector; no target (first responder).
	unsafe {
		NSMenuItem::initWithTitle_action_keyEquivalent(
			NSMenuItem::alloc(mtm),
			&NSString::from_str(title),
			Some(action),
			&NSString::from_str(key),
		)
	}
}

fn submenu(
	mtm: MainThreadMarker,
	title: &str,
	items: &[(&str, Sel, &str)],
) -> Retained<NSMenuItem> {
	let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(title));
	for &(title, action, key) in items {
		menu.addItem(&menu_item(mtm, title, action, key));
	}
	let item = NSMenuItem::new(mtm);
	item.setSubmenu(Some(&menu));
	item
}

/// The menu bar shown while an editor window is key: what it takes for the
/// standard shortcuts to reach the plugin's text fields and the window.
/// Deliberately without Quit: the process belongs to the host.
fn main_menu(mtm: MainThreadMarker) -> Retained<NSMenu> {
	let bar = NSMenu::new(mtm);
	// The application menu (AppKit titles it itself).
	bar.addItem(&submenu(mtm, "", &[]));
	bar.addItem(&submenu(
		mtm,
		"Edit",
		&[
			("Undo", sel!(undo:), "z"),
			("Redo", sel!(redo:), "Z"),
			("Cut", sel!(cut:), "x"),
			("Copy", sel!(copy:), "c"),
			("Paste", sel!(paste:), "v"),
			("Select All", sel!(selectAll:), "a"),
		],
	));
	bar.addItem(&submenu(
		mtm,
		"Window",
		&[
			("Minimize", sel!(performMiniaturize:), "m"),
			("Close", sel!(performClose:), "w"),
		],
	));
	bar
}

/// Starts AppKit in this process (once): the application object, set up as
/// a windowed helper of another app, and the switch of the main thread to
/// the application's loop.
fn start_app(mtm: MainThreadMarker) {
	if APP_STARTED.replace(true) {
		return;
	}
	let app = NSApplication::sharedApplication(mtm);
	// Windows and keyboard focus, but no Dock icon and no entry in the app
	// switcher: to the user the editor belongs to Cadenza.
	app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
	if app.delegate().is_none() {
		let delegate = AppDelegate::new(mtm);
		app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
		APP_DELEGATE.with(|kept| *kept.borrow_mut() = Some(delegate));
	}
	app.setMainMenu(Some(&main_menu(mtm)));
	// The process also runs the audio thread: no App Nap, no timer
	// coalescing (the Mac may still go to sleep when idle).
	let activity = NSProcessInfo::processInfo().beginActivityWithOptions_reason(
		NSActivityOptions::UserInitiatedAllowingIdleSystemSleep
			| NSActivityOptions::LatencyCritical,
		&NSString::from_str("hosting an audio plugin and its editor"),
	);
	ACTIVITY.with(|kept| *kept.borrow_mut() = Some(activity));
	// Only now: whoever looks at the flag (the main thread's loop, possibly
	// from inside the calls above) may use the application object.
	APP_WANTED.store(true, Ordering::Release);
	// End the plain run loop of the main thread: its owner then runs the
	// application's loop instead (`main_thread::macos`).
	if !app.isRunning()
		&& let Some(main) = CFRunLoop::main()
	{
		main.stop();
	}
}

/// Whether AppKit was set up in this process.
pub(crate) fn app_wanted() -> bool {
	APP_WANTED.load(Ordering::Acquire)
}

/// Whether the application's own loop is running. Only meaningful (and only
/// to be called) once [`app_wanted`].
pub(crate) fn app_running() -> bool {
	MainThreadMarker::new().is_some_and(|mtm| NSApplication::sharedApplication(mtm).isRunning())
}

/// Runs the application's loop on the calling (main) thread.
pub(crate) fn run_app() {
	if let Some(mtm) = MainThreadMarker::new() {
		NSApplication::sharedApplication(mtm).run();
	}
}

/// A newly created editor window.
pub(crate) struct EditorWindow {
	pub top: Window,
}

/// The editor windows of the plugin main thread (the counterpart of the X11
/// connection; it only exists on the main thread of the process).
pub(crate) struct Display {
	mtm: MainThreadMarker,
}

impl Display {
	/// Starts AppKit on first use. Fails off the main thread of the process.
	pub fn connect() -> Result<Self, String> {
		let mtm = MainThreadMarker::new().ok_or(NOT_MAIN_THREAD)?;
		start_app(mtm);
		Ok(Self { mtm })
	}

	fn app(&self) -> Retained<NSApplication> {
		NSApplication::sharedApplication(self.mtm)
	}

	/// Brings this process to the front, so the editor (and any dialog the
	/// plugin shows while creating it) is not left behind the host's window.
	pub fn activate(&self) {
		let app = self.app();
		// The cooperative `activate` does not bring a process forward that the
		// frontmost app did not yield to; this still does.
		#[allow(deprecated)]
		app.activateIgnoringOtherApps(true);
		if !app.isRunning() {
			ACTIVATE_PENDING.set(true);
		}
	}

	/// Where a new window of `plugin_id` goes: where the user left the last
	/// one if that is still on a screen, else centered on the screen under
	/// the pointer.
	fn place(&self, window: &NSWindow, plugin_id: &str) {
		let screens = NSScreen::screens(self.mtm).to_vec();
		let contains = |frame: NSRect, p: NSPoint| {
			p.x >= frame.origin.x
				&& p.x < frame.origin.x + frame.size.width
				&& p.y >= frame.origin.y
				&& p.y <= frame.origin.y + frame.size.height
		};
		let frame = window.frame();
		if let Some((x, top)) = super::remembered_position(plugin_id) {
			let point = NSPoint::new(f64::from(x), f64::from(top));
			// Its title bar has to be reachable.
			let grip = NSPoint::new(point.x + frame.size.width / 2.0, point.y - 1.0);
			if screens.iter().any(|s| contains(s.visibleFrame(), grip)) {
				window.setFrameTopLeftPoint(point);
				return;
			}
		}
		let pointer = NSEvent::mouseLocation();
		let screen = screens
			.iter()
			.find(|s| contains(s.frame(), pointer))
			.cloned()
			.or_else(|| NSScreen::mainScreen(self.mtm))
			.or_else(|| screens.first().cloned());
		let Some(screen) = screen else {
			window.center();
			return;
		};
		let area = screen.visibleFrame();
		let x = area.origin.x + ((area.size.width - frame.size.width) / 2.0).max(0.0);
		// A window taller than the screen keeps its title bar on it.
		let drop = ((area.size.height - frame.size.height) / 2.0).max(0.0);
		let top = area.origin.y + area.size.height - drop;
		window.setFrameTopLeftPoint(NSPoint::new(x.round(), top.round()));
	}

	fn style(resizable: bool) -> NSWindowStyleMask {
		let mut style = NSWindowStyleMask::Titled
			| NSWindowStyleMask::Closable
			| NSWindowStyleMask::Miniaturizable;
		if resizable {
			style |= NSWindowStyleMask::Resizable;
		}
		style
	}

	/// Creates a hidden top-level window titled `title` whose content area is
	/// `width` x `height` points.
	pub fn create_window(
		&self,
		title: &str,
		plugin_id: &str,
		width: u32,
		height: u32,
		resizable: bool,
	) -> Result<EditorWindow, String> {
		let mtm = self.mtm;
		let content = NSRect::new(
			NSPoint::new(0.0, 0.0),
			NSSize::new(f64::from(width.max(1)), f64::from(height.max(1))),
		);
		let id = NEXT_ID.get();
		NEXT_ID.set(id.wrapping_add(1).max(1));
		let this = EditorNsWindow::alloc(mtm).set_ivars(WindowIvars { id });
		// SAFETY: the designated initializer of `NSWindow`, with its own
		// signature; released-when-closed is turned off right below.
		let window: Retained<EditorNsWindow> = unsafe {
			msg_send![
				super(this),
				initWithContentRect: content,
				styleMask: Self::style(resizable),
				backing: NSBackingStoreType::Buffered,
				defer: false,
			]
		};
		// SAFETY: we hold the only owning reference and release it ourselves.
		unsafe { window.setReleasedWhenClosed(false) };
		window.setRestorable(false);
		window.setTabbingMode(NSWindowTabbingMode::Disallowed);
		// Shown on the Space the user is on, including the one of a
		// full-screen host window, and never a full-screen Space of its own.
		window.setCollectionBehavior(
			NSWindowCollectionBehavior::FullScreenAuxiliary
				| NSWindowCollectionBehavior::MoveToActiveSpace,
		);
		window.setTitle(&NSString::from_str(title));
		Self::disable_zoom(&window);
		self.place(&window, plugin_id);

		let delegate = WindowDelegate::new(mtm, id);
		window.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
		WINDOWS.with(|w| {
			w.borrow_mut().insert(
				id,
				Entry {
					window,
					_delegate: delegate,
					plugin_id: plugin_id.to_string(),
					title: title.to_string(),
				},
			);
		});
		Ok(EditorWindow { top: id })
	}

	fn disable_zoom(window: &NSWindow) {
		if let Some(button) = window.standardWindowButton(NSWindowButton::ZoomButton) {
			button.setEnabled(false);
		}
	}

	/// The view plugins embed into: the content view of window `top`.
	pub fn content_window(&self, top: Window) -> Option<Content> {
		let view = window(top)?.contentView()?;
		Some(Retained::as_ptr(&view) as Content)
	}

	pub fn set_title(&self, id: Window, title: &str) {
		let Some(window) = window(id) else {
			return;
		};
		window.setTitle(&NSString::from_str(title));
		WINDOWS.with(|w| {
			if let Some(entry) = w.borrow_mut().get_mut(&id) {
				entry.title = title.to_string();
			}
		});
	}

	/// Lets the user resize the window or not (the size itself is set with
	/// [`Display::resize`]).
	pub fn set_size_hints(&self, id: Window, _width: u32, _height: u32, resizable: bool) {
		let Some(window) = window(id) else {
			return;
		};
		let wanted = Self::style(resizable);
		if window.styleMask() != wanted {
			window.setStyleMask(wanted);
			Self::disable_zoom(&window);
		}
	}

	/// Gives the content area of the window this size, keeping its top-left
	/// corner where it is.
	pub fn resize(&self, id: Window, width: u32, height: u32) {
		let Some(window) = window(id) else {
			return;
		};
		let frame = window.frame();
		let size = window
			.frameRectForContentRect(NSRect::new(
				NSPoint::new(0.0, 0.0),
				NSSize::new(f64::from(width.max(1)), f64::from(height.max(1))),
			))
			.size;
		let top = frame.origin.y + frame.size.height;
		window.setFrame_display(
			NSRect::new(NSPoint::new(frame.origin.x, top - size.height), size),
			true,
		);
	}

	/// Shows the window in front of the other apps' windows and gives it the
	/// keyboard.
	pub fn show(&self, id: Window) {
		let Some(window) = window(id) else {
			return;
		};
		if window.isMiniaturized() {
			window.deminiaturize(None);
		}
		// Visible even if the system refuses to activate this process.
		window.orderFrontRegardless();
		window.makeKeyWindow();
		self.activate();
	}

	/// Shows the window in front without giving it the keyboard or bringing
	/// this process forward: for an editor the host restores on its own (a
	/// reloaded project), while the user is working in the host's window.
	pub fn show_behind_the_keyboard(&self, id: Window) {
		let Some(window) = window(id) else {
			return;
		};
		if window.isMiniaturized() {
			window.deminiaturize(None);
		}
		window.orderFrontRegardless();
	}

	pub fn hide(&self, id: Window) {
		if let Some(window) = window(id) {
			window.orderOut(None);
		}
	}

	pub fn destroy(&self, id: Window) {
		let Some(entry) = WINDOWS.with(|w| w.borrow_mut().remove(&id)) else {
			return;
		};
		entry.window.setDelegate(None);
		entry.window.orderOut(None);
		entry.window.close();
	}

	/// What happened to our windows since the last call.
	pub fn events(&self) -> Result<Vec<(Window, WindowEvent)>, String> {
		if ACTIVATE_PENDING.get() && self.app().isRunning() {
			// Asked for before the application had launched, when the system
			// does not honour it yet.
			ACTIVATE_PENDING.set(false);
			self.activate();
		}
		Ok(EVENTS.with(|events| std::mem::take(&mut *events.borrow_mut())))
	}

	/// Whether a nested user-interface loop is running on this thread: an
	/// application-modal window, a sheet on one of our windows, or a run of
	/// the loop in a mode other than the default one (modal panels, menu and
	/// drag tracking). Plugin code that started it may be further up the
	/// stack, so its editor must not be torn down now.
	pub fn nested_ui(&self) -> bool {
		// All three are always evaluated, so each call is exercised (and
		// checked by objc2 in debug builds) every time.
		let modal = self.app().modalWindow().is_some();
		let windows: Vec<_> =
			WINDOWS.with(|w| w.borrow().values().map(|e| e.window.clone()).collect());
		let sheet = windows
			.iter()
			.filter(|w| w.attachedSheet().is_some())
			.count() != 0;
		// SAFETY: reading an immutable constant of CoreFoundation.
		let default = unsafe { kCFRunLoopDefaultMode }.map(|m| m.to_string());
		let mode = CFRunLoop::main()
			.and_then(|l| l.current_mode())
			.map(|m| m.to_string());
		let nested_mode = mode.is_some() && mode != default;
		modal || sheet || nested_mode
	}

	/// With `CADENZA_PLUGIN_LOG` set: one line on stderr about a freshly
	/// opened editor, what the plugin made of the window (for bug reports;
	/// the child's stderr is the host's).
	pub fn log_opened(&self, id: Window, plugin_id: &str) {
		if std::env::var_os("CADENZA_PLUGIN_LOG").is_none() {
			return;
		}
		let Some(window) = window(id) else {
			return;
		};
		let (width, height) = content_size(&window);
		let views = window.contentView().map_or(0, |v| v.subviews().count());
		eprintln!(
			"cadenza-plugin-sandbox: editor of {plugin_id}: {width}x{height} points, {views} plugin view(s)"
		);
	}
}

/// The content size of this process's editor window titled exactly `title`,
/// if there is one (windows of other processes cannot be looked up by title
/// without the user's screen-recording permission). For tests and
/// diagnostics; only answers on the main thread.
pub fn find_window_titled(title: &str) -> Result<Option<(u32, u32)>, String> {
	if MainThreadMarker::new().is_none() {
		return Ok(None);
	}
	let found = WINDOWS.with(|w| {
		w.borrow()
			.values()
			.find(|e| e.title == title)
			.map(|e| e.window.clone())
	});
	Ok(found.map(|w| content_size(&w)))
}
