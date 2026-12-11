//! The macOS half of the scripted test editors (`clap_gui`, `vst3_gain`): a
//! child `NSView` in the parent view the host passed.
//!
//! On macOS the editor window belongs to the plugin's process (the sandbox
//! child), where a test cannot look. So the view checks from the inside what
//! the host gave it and appends the facts, one `key=value` line each, to
//! `$CADENZA_TEST_GUI_REPORT/<pid>.txt`:
//! - on creation: `main_thread`, `policy` (activation policy of the process),
//!   `bundle_id` / `running_app_bundle_id` (empty for an unbundled process),
//!   `parent_flipped`;
//! - `app_running=true` once `NSApp` runs its loop;
//! - `window_visible=true` and `content=320x240` once the window is on
//!   screen with the size the plugin asked the host for, with
//!   `active_at_show` (whether the process is the active application then);
//! - then it posts itself a mouse click and an application-defined event:
//!   `mouse_down=true` and `app_event=true` prove that the application loop
//!   dispatches events to the window and its views;
//! - then it resizes the window as a user would (360x280) and reports
//!   `host_resize=360x280` when the host passes that size on to the plugin;
//! - `nested=begin` / `nested=end ...` around a loop on the main run loop in
//!   the modal-panel mode, started from the event handler when the plugin's
//!   `nest` control is on (what a plugin's modal dialog does to its host);
//!   `nest_stops=<n> ...` before the end: how often a run of it was stopped;
//! - `removed=true` when the view is destroyed, preceded by
//!   `destroyed_while_nested=true` if that happens inside the nested loop.
//!
//! The plugin's `close` control makes the view click the close button in
//! the title bar of the host's window.

use std::cell::Cell;
use std::ffi::c_void;
use std::io::Write;
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
	NSApplication, NSApplicationActivationPolicy, NSEvent, NSEventMask, NSEventModifierFlags,
	NSEventType, NSModalPanelRunLoopMode, NSResponder, NSRunningApplication, NSView,
	NSWindowButton,
};
use objc2_core_foundation::{CFRunLoop, CFRunLoopRunResult, CFString};
use objc2_foundation::{NSBundle, NSObject, NSPoint, NSProcessInfo, NSRect, NSSize, NSString};

/// Subtypes of the application-defined events the view posts to itself.
const PING: i16 = 0x4341;
const NEST: i16 = 0x4342;

/// The size the scripted "user" resizes the window to.
const USER_SIZE: (u32, u32) = (360, 280);

/// Ticks between posting the events and the next step.
const SETTLE_TICKS: u32 = 10;

/// How long the nested run of the loop lasts.
const NEST_SECONDS: f64 = 2.5;

thread_local! {
	/// The nested loop is running (the event handler is on the stack).
	static NESTED: Cell<bool> = const { Cell::new(false) };
}

/// Appends `key=value` to this process's report file, if a test asked for one.
pub fn report(key: &str, value: impl std::fmt::Display) {
	let Some(dir) = std::env::var_os("CADENZA_TEST_GUI_REPORT") else {
		return;
	};
	let path = std::path::PathBuf::from(dir).join(format!("{}.txt", std::process::id()));
	if let Ok(mut file) = std::fs::OpenOptions::new()
		.create(true)
		.append(true)
		.open(path)
	{
		let _ = writeln!(file, "{key}={value}");
	}
}

define_class!(
	// SAFETY:
	// - `NSView` may be subclassed; the overrides keep its contract.
	// - `TestView` does not implement `Drop`.
	#[unsafe(super(NSView, NSResponder, NSObject))]
	#[thread_kind = MainThreadOnly]
	struct TestView;

	impl TestView {
		// A click reaches the view even while its window is not the key one.
		#[unsafe(method(acceptsFirstMouse:))]
		fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
			true
		}

		#[unsafe(method(mouseDown:))]
		fn mouse_down(&self, _event: &NSEvent) {
			report("mouse_down", true);
		}
	}
);

/// What a plugin's modal dialog does: runs the main run loop in the
/// modal-panel mode from inside an event handler, then goes on using its view.
fn nest(view: &TestView) {
	report("nested", "begin");
	NESTED.set(true);
	// SAFETY: reading an immutable AppKit constant; `NSString` is toll-free
	// bridged to `CFString`.
	let mode: &CFString =
		unsafe { &*(NSModalPanelRunLoopMode as *const NSString).cast::<CFString>() };
	// Like a modal session, the loop goes on when a run of it is stopped (on
	// macOS 15 one is, when the host raises the window during it).
	let started = Instant::now();
	let (mut stops, mut app_ran) = (0, true);
	loop {
		let left = NEST_SECONDS - started.elapsed().as_secs_f64();
		if left <= 0.0 {
			break;
		}
		let result = CFRunLoop::run_in_mode(Some(mode), left, false);
		if result == CFRunLoopRunResult::Finished {
			// Nothing to wait on in this mode: do not spin.
			std::thread::sleep(Duration::from_millis(1));
		} else if result == CFRunLoopRunResult::Stopped {
			stops += 1;
			// A host only has a reason to stop the loop while its
			// application is not running.
			app_ran &= MainThreadMarker::new()
				.is_some_and(|mtm| NSApplication::sharedApplication(mtm).isRunning());
		}
	}
	NESTED.set(false);
	view.setNeedsDisplay(true);
	report("nest_stops", format!("{stops} app_running={app_ran}"));
	report(
		"nested",
		format!("end in_window={}", view.window().is_some()),
	);
}

/// What the plugin's controls ask of the view.
#[derive(Debug, Clone, Copy, Default)]
pub struct Controls {
	pub close: bool,
	pub nest: bool,
}

/// The test editor's view. The objects are kept as integers so the plugin's
/// state stays `Send`; they are only touched on the main thread.
#[derive(Default)]
pub struct ChildView {
	view: usize,
	monitor: usize,
	running_reported: bool,
	shown_reported: bool,
	events_posted: bool,
	settle: u32,
	user_resized: bool,
	host_resize_reported: bool,
	nest_sent: bool,
	close_sent: bool,
}

impl ChildView {
	/// Adds the view to `parent` (an `NSView*`) and reports what the process
	/// looks like from the inside.
	pub fn create(parent: *mut c_void, width: u32, height: u32) -> Option<Self> {
		let mtm = MainThreadMarker::new();
		report("main_thread", mtm.is_some());
		let mtm = mtm?;
		if parent.is_null() {
			return None;
		}
		// SAFETY: the host passes a live `NSView` that outlives the editor.
		let parent: &NSView = unsafe { &*parent.cast::<NSView>() };
		let app = NSApplication::sharedApplication(mtm);
		let policy = match app.activationPolicy() {
			NSApplicationActivationPolicy::Regular => "regular",
			NSApplicationActivationPolicy::Accessory => "accessory",
			NSApplicationActivationPolicy::Prohibited => "prohibited",
			_ => "unknown",
		};
		report("policy", policy);
		let id = |id: Option<Retained<NSString>>| id.map(|s| s.to_string()).unwrap_or_default();
		report("bundle_id", id(NSBundle::mainBundle().bundleIdentifier()));
		report(
			"running_app_bundle_id",
			id(NSRunningApplication::currentApplication().bundleIdentifier()),
		);
		report("parent_flipped", parent.isFlipped());

		let frame = NSRect::new(
			NSPoint::new(0.0, 0.0),
			NSSize::new(f64::from(width), f64::from(height)),
		);
		let this = TestView::alloc(mtm).set_ivars(());
		// SAFETY: the designated initializer of `NSView`, with its signature.
		let view: Retained<TestView> = unsafe { msg_send![super(this), initWithFrame: frame] };
		parent.addSubview(&view);

		let handler_view = view.clone();
		let handler = RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
			// SAFETY: AppKit passes a live event.
			let e = unsafe { event.as_ref() };
			if e.r#type() == NSEventType::ApplicationDefined {
				match e.subtype().0 {
					PING => report("app_event", true),
					NEST => nest(&handler_view),
					_ => {}
				}
			}
			event.as_ptr()
		});
		// SAFETY: the handler returns the event it was given.
		let monitor = unsafe {
			NSEvent::addLocalMonitorForEventsMatchingMask_handler(
				NSEventMask::ApplicationDefined,
				&handler,
			)
		};
		Some(Self {
			view: Retained::into_raw(view) as usize,
			monitor: monitor.map_or(0, |m| Retained::into_raw(m) as usize),
			..Self::default()
		})
	}

	fn view(&self) -> &TestView {
		// SAFETY: a retained view, released only by `destroy`.
		unsafe { &*(self.view as *const TestView) }
	}

	/// The host (or the plugin itself) gave the editor this size.
	pub fn set_size(&mut self, width: u32, height: u32) {
		self.view()
			.setFrameSize(NSSize::new(f64::from(width), f64::from(height)));
		if self.user_resized && !self.host_resize_reported && (width, height) == USER_SIZE {
			self.host_resize_reported = true;
			report("host_resize", format!("{width}x{height}"));
		}
	}

	fn post(&self, event: Option<Retained<NSEvent>>) {
		if let (Some(event), Some(mtm)) = (event, MainThreadMarker::new()) {
			NSApplication::sharedApplication(mtm).postEvent_atStart(&event, false);
		}
	}

	fn post_app_event(&self, window_number: isize, subtype: i16) {
		self.post(
			NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
				NSEventType::ApplicationDefined,
				NSPoint::new(0.0, 0.0),
				NSEventModifierFlags::empty(),
				NSProcessInfo::processInfo().systemUptime(),
				window_number,
				None,
				subtype,
				0,
				0,
			),
		);
	}

	/// One step of the script; called on the editor's timer once the plugin
	/// has asked the host for its 320x240.
	pub fn tick(&mut self, controls: Controls) {
		let Some(mtm) = MainThreadMarker::new() else {
			return;
		};
		let app = NSApplication::sharedApplication(mtm);
		let running = app.isRunning();
		if running && !self.running_reported {
			self.running_reported = true;
			report("app_running", true);
		}
		let Some(window) = self.view().window() else {
			return;
		};
		if !self.shown_reported {
			let content = window.contentRectForFrameRect(window.frame()).size;
			if !window.isVisible() || content != NSSize::new(320.0, 240.0) {
				return;
			}
			self.shown_reported = true;
			// `window_visible` last: tests wait for it, then read the others.
			report("active_at_show", app.isActive());
			report("content", "320x240");
			report("window_visible", true);
		}
		if !running {
			return;
		}
		if !self.events_posted {
			self.events_posted = true;
			let bounds = self.view().bounds();
			let centre = self.view().convertPoint_toView(
				NSPoint::new(bounds.size.width / 2.0, bounds.size.height / 2.0),
				None,
			);
			for kind in [NSEventType::LeftMouseDown, NSEventType::LeftMouseUp] {
				self.post(
					NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
						kind,
						centre,
						NSEventModifierFlags::empty(),
						NSProcessInfo::processInfo().systemUptime(),
						window.windowNumber(),
						None,
						0,
						1,
						1.0,
					),
				);
			}
			self.post_app_event(window.windowNumber(), PING);
			return;
		}
		if self.settle < SETTLE_TICKS {
			self.settle += 1;
			return;
		}
		if !self.user_resized {
			self.user_resized = true;
			window.setContentSize(NSSize::new(f64::from(USER_SIZE.0), f64::from(USER_SIZE.1)));
			return;
		}
		if controls.nest != self.nest_sent {
			self.nest_sent = controls.nest;
			if controls.nest {
				self.post_app_event(window.windowNumber(), NEST);
			}
		}
		if controls.close && !self.close_sent && !NESTED.get() {
			self.close_sent = true;
			match window.standardWindowButton(NSWindowButton::CloseButton) {
				// SAFETY: a click on a standard button, no sender.
				Some(button) => unsafe { button.performClick(None) },
				None => report("close_button", "missing"),
			}
		}
	}

	/// Removes the view from the host's window.
	pub fn destroy(self) {
		if NESTED.get() {
			report("destroyed_while_nested", true);
		}
		if self.monitor != 0 {
			// SAFETY: the monitor object `create` kept a reference to.
			unsafe {
				let monitor = Retained::from_raw(self.monitor as *mut AnyObject);
				if let Some(monitor) = monitor {
					NSEvent::removeMonitor(&monitor);
				}
			}
		}
		// SAFETY: the reference `create` kept.
		if let Some(view) = unsafe { Retained::from_raw(self.view as *mut TestView) } {
			view.removeFromSuperview();
		}
		report("removed", true);
	}
}
