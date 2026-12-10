//! The plugin main thread's loop on Windows: a Win32 message loop.
//!
//! Plugin editors are child windows of this thread, so their messages (and
//! those of the plugins' own timers, popups and dialogs) are dispatched here.
//! Jobs and services do not run from the loop itself but from the window
//! procedure of a hidden message-only window: a job posts [`WAKE`] to it and
//! a timer ticks it. That way they keep running inside *nested* message
//! loops this thread does not control: the system's modal loop while the
//! user drags or resizes an editor window, a plugin's popup menu or file
//! dialog. Without it the app would stall on its next `run_on_main` until
//! the user lets go.
//!
//! Such a nested loop can also start under a plugin call made by a job or a
//! service, with the state borrowed: [`tick`] then skips (the outer one
//! finishes the work), which is what keeps jobs from re-entering a plugin.

use std::cell::{Cell, RefCell};
use std::sync::mpsc::{Receiver, SyncSender};
use std::time::{Duration, Instant};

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

use super::{CALLBACK_POLL, Job, MainState, run_jobs, service};

const CLASS_NAME: PCWSTR = w!("CadenzaPluginMainThread");

/// Posted to the message-only window when a job was queued.
const WAKE: u32 = WM_APP + 1;

/// Id of the timer that keeps services running inside nested message loops.
const TICK_TIMER: usize = 1;

struct Loop {
	rx: Receiver<Job>,
	state: MainState,
}

thread_local! {
	static LOOP: RefCell<Option<Loop>> = const { RefCell::new(None) };
	static LAST_TICK: Cell<Option<Instant>> = const { Cell::new(None) };
}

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

/// Runs the queued jobs, then one service round. `false` once the job
/// senders are gone. Does nothing while an outer job or service is running.
fn tick() -> bool {
	LOOP.with(|cell| {
		let Ok(mut guard) = cell.try_borrow_mut() else {
			return true;
		};
		let Some(Loop { rx, state }) = guard.as_mut() else {
			return false;
		};
		LAST_TICK.set(Some(Instant::now()));
		if !run_jobs(rx, state) {
			return false;
		}
		service(state);
		true
	})
}

/// How long until the next service round is due: the next plugin timer, at
/// most [`CALLBACK_POLL`] after the previous round.
fn until_due() -> Duration {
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
	LOOP.with(|cell| {
		*cell.borrow_mut() = Some(Loop {
			rx,
			state: MainState::default(),
		});
	});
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
	LOOP.with(|cell| cell.borrow_mut().take());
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
