//! The plugin main thread on macOS when it is the *process* main thread: the
//! main run loop.
//!
//! AppKit windows, and with them every plugin editor, only work on the main
//! thread of their process, and plugin GUIs count on its run loop (timers,
//! the main dispatch queue). The sandbox child therefore gives its main
//! thread to the plugin ([`adopt`]) instead of spawning one. Jobs and services
//! (`driven.rs`) run from a run-loop source (signalled per job) and a timer,
//! both in the common modes, so they keep running while AppKit tracks a
//! window drag, a menu or a modal panel.
//!
//! AppKit itself starts with the first editor (`editor/cocoa.rs`): until then
//! the thread only runs the CoreFoundation loop, so a plugin that never shows
//! a window never connects to the window server (offline renders, sessions
//! without a display). The first editor asks for the switch to the
//! application's own loop, which then runs for the rest of the process.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use objc2::rc::autoreleasepool;
use objc2_core_foundation::{
	CFAbsoluteTimeGetCurrent, CFRetained, CFRunLoop, CFRunLoopRunResult, CFRunLoopSource,
	CFRunLoopSourceContext, CFRunLoopTimer, kCFRunLoopCommonModes, kCFRunLoopDefaultMode,
};

use super::{CALLBACK_POLL, Job, driven};
use crate::editor::cocoa;

/// Shortest pause between two rounds, whatever the plugins' timers ask for.
const MIN_PAUSE: Duration = Duration::from_millis(1);

/// How long queued jobs wait for the application's loop to take over before
/// they run without it (something keeps the main thread in a loop of its
/// own: the editor then still opens, in an application that is not running).
const SWITCH_PATIENCE: Duration = Duration::from_secs(2);

thread_local! {
	/// When jobs started to wait for the application's loop.
	static SWITCH_STARTED: Cell<Option<Instant>> = const { Cell::new(None) };
	/// The timer behind the periodic rounds, re-armed after each one.
	static TIMER: RefCell<Option<CFRetained<CFRunLoopTimer>>> = const { RefCell::new(None) };
	/// The source jobs signal.
	static SOURCE: RefCell<Option<CFRetained<CFRunLoopSource>>> = const { RefCell::new(None) };
}

/// Wakes the adopted main thread from any thread.
pub(super) struct Waker {
	source: CFRetained<CFRunLoopSource>,
	run_loop: CFRetained<CFRunLoop>,
}

// SAFETY: `CFRunLoopSourceSignal` and `CFRunLoopWakeUp`, the only calls made
// through these references, are documented as thread-safe.
unsafe impl Send for Waker {}
// SAFETY: as above.
unsafe impl Sync for Waker {}

impl Waker {
	pub fn wake(&self) {
		self.source.signal();
		self.run_loop.wake_up();
	}
}

/// The process main thread, set up as the plugin main thread but not running
/// its loop yet.
pub(crate) struct Adopted(());

/// Whether AppKit was asked for but its loop has not taken over yet.
pub(super) fn switching() -> bool {
	cocoa::app_wanted() && !cocoa::app_running()
}

/// Whether the next queued job has to wait: the job before it started AppKit
/// (it prepared an editor), and the plugin is to create its GUI in a running
/// application, as in any other host.
pub(super) fn jobs_wait_for_app() -> bool {
	if !switching() {
		SWITCH_STARTED.set(None);
		return false;
	}
	let started = SWITCH_STARTED.get().unwrap_or_else(|| {
		let now = Instant::now();
		SWITCH_STARTED.set(Some(now));
		now
	});
	started.elapsed() < SWITCH_PATIENCE
}

/// One round, then the timer re-armed for the next one.
fn round() {
	autoreleasepool(|_| {
		driven::tick();
	});
	rearm();
}

fn rearm() {
	// While a job or a service is on the stack (a plugin's nested loop) the
	// next round cannot run anyway: do not spin on an overdue timer.
	let wait = if driven::busy() {
		CALLBACK_POLL
	} else {
		driven::until_due().max(MIN_PAUSE)
	};
	TIMER.with(|timer| {
		if let Some(timer) = timer.borrow().as_ref() {
			timer.set_next_fire_date(CFAbsoluteTimeGetCurrent() + wait.as_secs_f64());
		}
	});
}

unsafe extern "C-unwind" fn on_source(_info: *mut c_void) {
	round();
}

unsafe extern "C-unwind" fn on_timer(_timer: *mut CFRunLoopTimer, _info: *mut c_void) {
	if driven::until_due().is_zero() {
		round();
	} else {
		rearm();
	}
	// The stop requested with AppKit only ends the innermost run of the loop:
	// repeat it if that was a nested one a plugin had started.
	if !driven::busy()
		&& switching()
		&& let Some(main) = CFRunLoop::main()
	{
		main.stop();
	}
}

/// Makes the calling thread, which must be the main thread of the process,
/// the plugin main thread fed by `rx`.
pub(super) fn adopt(rx: Receiver<Job>) -> Result<(Adopted, Waker), String> {
	// SAFETY: plain query of the calling thread.
	if unsafe { libc::pthread_main_np() } != 1 {
		return Err("only the main thread of the process can be adopted".into());
	}
	let run_loop = CFRunLoop::main().ok_or("the process has no main run loop")?;
	let mut context = CFRunLoopSourceContext {
		version: 0,
		info: std::ptr::null_mut(),
		retain: None,
		release: None,
		copyDescription: None,
		equal: None,
		hash: None,
		schedule: None,
		cancel: None,
		perform: Some(on_source),
	};
	// SAFETY: a version 0 context that is copied by the call; the callback is
	// a plain function that uses no context.
	let source = unsafe { CFRunLoopSource::new(None, 0, &mut context) }
		.ok_or("the run-loop source of the plugin main thread could not be created")?;
	// SAFETY: a plain function as the callback, no context.
	let timer = unsafe {
		CFRunLoopTimer::new(
			None,
			CFAbsoluteTimeGetCurrent() + CALLBACK_POLL.as_secs_f64(),
			CALLBACK_POLL.as_secs_f64(),
			0,
			0,
			Some(on_timer),
			std::ptr::null_mut(),
		)
	}
	.ok_or("the timer of the plugin main thread could not be created")?;
	driven::install(rx);
	// SAFETY: reading an immutable constant of CoreFoundation.
	let common = unsafe { kCFRunLoopCommonModes };
	run_loop.add_source(Some(&source), common);
	run_loop.add_timer(Some(&timer), common);
	TIMER.with(|cell| *cell.borrow_mut() = Some(timer));
	SOURCE.with(|cell| *cell.borrow_mut() = Some(source.clone()));
	Ok((Adopted(()), Waker { source, run_loop }))
}

impl Adopted {
	/// Runs the plugin main thread's loop on the calling (main) thread. Never
	/// returns: the process ends from another thread.
	pub(crate) fn run(self) -> ! {
		loop {
			if cocoa::app_wanted() {
				// Jobs may have been left for the application's loop: have it
				// run them at once.
				SOURCE.with(|source| {
					if let Some(source) = source.borrow().as_ref() {
						source.signal();
					}
				});
				// Returns only if something stopped the application loop (a
				// plugin calling `stop:`): start it again.
				cocoa::run_app();
			} else {
				// SAFETY: reading an immutable constant of CoreFoundation.
				let mode = unsafe { kCFRunLoopDefaultMode };
				// Returns when the first editor stops the loop to hand over to
				// AppKit, or after the timeout.
				let result = autoreleasepool(|_| CFRunLoop::run_in_mode(mode, 3600.0, false));
				if result == CFRunLoopRunResult::Finished {
					// Nothing to wait on (cannot happen with our source and
					// timer installed): do not spin.
					std::thread::sleep(CALLBACK_POLL);
				}
			}
		}
	}
}
