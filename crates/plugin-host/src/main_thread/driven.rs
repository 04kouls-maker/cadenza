//! Jobs and services of a plugin main thread whose loop belongs to the OS
//! (the Win32 message loop, the macOS run loop).
//!
//! There the work does not run from a loop of ours but from callbacks the
//! native loop makes (a posted message, a run-loop source, a timer), so it
//! keeps running inside *nested* loops this thread does not control: the
//! system's modal loop while the user drags or resizes an editor window, a
//! plugin's popup menu or file dialog. Without it the app would stall on its
//! next `run_on_main` until the user lets go.
//!
//! Such a nested loop can also start under a plugin call made by a job or a
//! service, with the state borrowed: [`tick`] then skips (the outer one
//! finishes the work), which is what keeps jobs from re-entering a plugin.

use std::cell::{Cell, RefCell};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use super::{CALLBACK_POLL, Job, MainState, service};

struct Loop {
	rx: Receiver<Job>,
	state: MainState,
}

thread_local! {
	static LOOP: RefCell<Option<Loop>> = const { RefCell::new(None) };
	static LAST_TICK: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Makes the calling thread the one [`tick`] works on.
pub(super) fn install(rx: Receiver<Job>) {
	LOOP.with(|cell| {
		*cell.borrow_mut() = Some(Loop {
			rx,
			state: MainState::default(),
		});
	});
}

/// Drops the plugins of this thread (the end of its loop).
#[cfg(windows)]
pub(super) fn uninstall() {
	LOOP.with(|cell| cell.borrow_mut().take());
}

/// Whether a job or a service is running right now (further up the stack).
#[cfg(target_os = "macos")]
pub(super) fn busy() -> bool {
	LOOP.with(|cell| cell.try_borrow_mut().is_err())
}

/// Runs the queued jobs, then one service round. `false` once the job
/// senders are gone. Does nothing while an outer job or service is running.
pub(super) fn tick() -> bool {
	LOOP.with(|cell| {
		let Ok(mut guard) = cell.try_borrow_mut() else {
			return true;
		};
		let Some(Loop { rx, state }) = guard.as_mut() else {
			return false;
		};
		LAST_TICK.set(Some(Instant::now()));
		#[cfg(not(target_os = "macos"))]
		if !super::run_jobs(rx, state) {
			return false;
		}
		#[cfg(target_os = "macos")]
		loop {
			// A job started AppKit: what is queued behind it (the editor it
			// prepared) waits for the application's loop, and so does this
			// service round (for milliseconds; the wait is bounded).
			if super::macos::jobs_wait_for_app() {
				return true;
			}
			match rx.try_recv() {
				Ok(job) => job(state),
				Err(std::sync::mpsc::TryRecvError::Empty) => break,
				Err(std::sync::mpsc::TryRecvError::Disconnected) => return false,
			}
		}
		service(state);
		#[cfg(target_os = "macos")]
		poll_fds(state);
		true
	})
}

/// How long until the next service round is due: the next plugin timer, at
/// most [`CALLBACK_POLL`] after the previous round.
pub(super) fn until_due() -> Duration {
	let now = Instant::now();
	let periodic = LAST_TICK.get().map_or(Duration::ZERO, |t| {
		(t + CALLBACK_POLL).saturating_duration_since(now)
	});
	LOOP.with(|cell| {
		let Ok(guard) = cell.try_borrow() else {
			return periodic;
		};
		guard
			.as_ref()
			.and_then(|l| crate::editor::next_deadline(&l.state))
			.map_or(periodic, |t| t.saturating_duration_since(now).min(periodic))
	})
}

/// Serves the descriptors plugins registered (CLAP posix-fd-support) that are
/// ready right now. The run loop does not wait on them: they are looked at
/// once per round.
#[cfg(target_os = "macos")]
fn poll_fds(state: &mut MainState) {
	let mut fds: Vec<libc::pollfd> = Vec::new();
	let mut owners = Vec::new();
	crate::editor::collect_fds(state, &mut fds, &mut owners);
	if fds.is_empty() {
		return;
	}
	// SAFETY: `fds` is a valid array of `fds.len()` pollfds; no waiting.
	let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 0) };
	if n <= 0 {
		return;
	}
	let ready: Vec<_> = fds
		.iter()
		.zip(&owners)
		.filter(|(p, _)| p.revents != 0)
		.map(|(p, o)| (p.fd, p.revents, *o))
		.collect();
	let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		crate::editor::dispatch_fds(state, &ready);
	}));
}
