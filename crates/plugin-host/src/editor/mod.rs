//! Plugin editor windows (CLAP `gui`, VST3 `IPlugView`) and the parameter
//! edits they make.
//!
//! # Where editors live
//!
//! A GUI must be created in the process (and on the thread) that owns the
//! plugin instance: the shared `cadenza-plugin-main` thread, in this process
//! for in-process instances and in the sandbox child for sandboxed ones. The
//! main thread loop (see `main_thread.rs`) polls the X11 connection, the file
//! descriptors plugins register (CLAP posix-fd-support, VST3 `IRunLoop` event
//! handlers) and runs their timers (CLAP timer-support, VST3 `IRunLoop`
//! timers) between jobs, so editors stay responsive while audio runs on its
//! own thread. On Windows the same thread runs a Win32 message loop instead
//! (it waits on a wake-up event and the thread's message queue), which
//! dispatches the messages of the editor windows and of the plugins' own
//! child windows and timers.
//!
//! macOS only shows windows on the main thread of a process, so editors
//! exist there for sandboxed instances only: the sandbox child gives its main
//! thread to the plugin and runs AppKit's loop on it once the first editor
//! opens (`main_thread/macos.rs`). An in-process instance reports an error
//! that says so.
//!
//! Editor windows: the editor is embedded into a top-level window Cadenza
//! creates, an X11 one on Linux/BSD (`x11.rs`; XWayland on Wayland), a Win32
//! one on Windows (`win32.rs`) and an AppKit one on macOS (`cocoa.rs`); CLAP
//! plugins that cannot embed get a floating window of their own instead.
//! Both sides of resizing are handled (plugin requests, user resizes when
//! the plugin allows them) and the close button closes the editor.
//!
//! # Parameter feedback
//!
//! Edits made in a plugin's GUI are reported as [`EditorEvent`]s (gesture
//! begin / value / gesture end, by Cadenza param id and plain value), polled
//! with [`PluginEditor::poll`]:
//! - CLAP plugins emit them as output events of `process` / `params.flush`
//!   on the audio thread; the processor pushes them, allocation-free, into a
//!   wait-free ring buffer read by `poll`.
//! - VST3 plugins call `IComponentHandler::beginEdit/performEdit/endEdit` on
//!   the main thread; the handler forwards the value to the audio processor
//!   (another ring buffer) and queues the event for `poll`.
//! - Changes the plugin does not report as parameters (patch browser, ...)
//!   raise [`EditorEvent::StateChanged`]; [`PluginEditor::save_state`] reads
//!   the live instance's state.
//!
//! Sandboxed instances forward all of this over the sandbox control channel
//! (requests from the host only; the child queues events until polled), so the
//! audio path stays the same shared-memory round trip.

#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) mod x11;

#[cfg(windows)]
pub(crate) mod win32;

#[cfg(target_os = "macos")]
pub(crate) mod cocoa;

/// The window layer of this OS (`Display`, `EditorWindow`, `Content`).
#[cfg(target_os = "macos")]
pub(crate) use cocoa as platform;
#[cfg(windows)]
pub(crate) use win32 as platform;
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) use x11 as platform;

/// What identifies one of our top-level editor windows: an X11 window id, an
/// `HWND` on Windows, a number of our own on macOS.
#[cfg(windows)]
pub(crate) type WindowId = isize;
#[cfg(not(windows))]
pub(crate) type WindowId = u32;

/// Something the window manager or the user did to one of our windows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum WindowEvent {
	/// The plugin's content area now has this size (a user resize of the
	/// window minus our decorations, or our own request echoed back).
	Resized { width: u32, height: u32 },
	/// The user asked to close the window (its close button).
	CloseRequested,
	/// The window is gone.
	Destroyed,
	/// The window moved to a monitor with another scale factor (1.0 = 96
	/// dpi): the plugin has to be told and asked for its new size.
	#[cfg(windows)]
	ScaleChanged { scale: f64 },
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) mod font;
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) mod geometry;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use rtrb::{Consumer, Producer, RingBuffer};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::descriptor::PluginFormat;
use crate::error::PluginError;

/// Something that happened in (or to) a plugin editor since the last poll.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EditorEvent {
	/// The user grabbed a control (knob, slider) of parameter `param`.
	GestureBegin { param: String },
	/// Parameter `param` now has this plain value (inside a gesture, or a
	/// one-off change such as a click or a typed value).
	Value { param: String, value: f64 },
	/// The user released the control of `param`.
	GestureEnd { param: String },
	/// The plugin changed internal state that is not a parameter (e.g. loaded
	/// a patch from its own browser): capture its state to keep it.
	StateChanged,
	/// The editor window was closed by the user (or disappeared with its
	/// plugin process).
	Closed,
}

/// Capacity of the audio-thread → host feedback ring of one instance.
const FEEDBACK_CAPACITY: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum FeedbackKind {
	Begin,
	Value,
	End,
}

/// A parameter edit as pushed from the audio thread (plain value, descriptor
/// param index).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Feedback {
	pub kind: FeedbackKind,
	pub index: u32,
	pub value: f64,
}

/// Editor state shared between an instance's processor, its main-thread side
/// and its [`PluginEditor`] handles (in the process that owns the instance).
pub(crate) struct EditorShared {
	pub plugin_id: String,
	/// Cadenza param ids in descriptor order.
	param_ids: Vec<String>,
	pub open: AtomicBool,
	/// The user closed the editor; reported once as [`EditorEvent::Closed`].
	pub closed: AtomicBool,
	/// The plugin's state changed outside of parameters.
	pub dirty: AtomicBool,
	/// Events queued on the main thread (VST3 edits).
	queue: Mutex<Vec<EditorEvent>>,
	/// Events pushed by the audio thread (CLAP output events).
	ring: Mutex<Consumer<Feedback>>,
}

impl EditorShared {
	/// The shared state plus the audio-thread producer of its ring.
	pub fn new(plugin_id: &str, param_ids: Vec<String>) -> (Arc<Self>, Producer<Feedback>) {
		let (tx, rx) = RingBuffer::new(FEEDBACK_CAPACITY);
		let shared = Arc::new(Self {
			plugin_id: plugin_id.to_string(),
			param_ids,
			open: AtomicBool::new(false),
			closed: AtomicBool::new(false),
			dirty: AtomicBool::new(false),
			queue: Mutex::new(Vec::new()),
			ring: Mutex::new(rx),
		});
		(shared, tx)
	}

	pub fn param_id(&self, index: u32) -> Option<&str> {
		self.param_ids.get(index as usize).map(String::as_str)
	}

	fn queue(&self) -> MutexGuard<'_, Vec<EditorEvent>> {
		self.queue.lock().unwrap_or_else(|e| e.into_inner())
	}

	/// Queues an event from the main thread.
	pub fn push(&self, event: EditorEvent) {
		self.queue().push(event);
	}

	/// Converts a feedback record into an event (unknown params are dropped).
	pub fn event(&self, f: Feedback) -> Option<EditorEvent> {
		let param = self.param_id(f.index)?.to_string();
		Some(match f.kind {
			FeedbackKind::Begin => EditorEvent::GestureBegin { param },
			FeedbackKind::Value => EditorEvent::Value {
				param,
				value: f.value,
			},
			FeedbackKind::End => EditorEvent::GestureEnd { param },
		})
	}

	/// Everything since the last call, in order per source (the audio thread
	/// ring, then main-thread events, then state/close notifications).
	pub fn drain(&self) -> Vec<EditorEvent> {
		let mut out = Vec::new();
		{
			let mut ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
			while let Ok(f) = ring.pop() {
				out.extend(self.event(f));
			}
		}
		out.append(&mut self.queue());
		if self.dirty.swap(false, Ordering::AcqRel) {
			out.push(EditorEvent::StateChanged);
		}
		if self.closed.swap(false, Ordering::AcqRel) {
			self.open.store(false, Ordering::Release);
			out.push(EditorEvent::Closed);
		}
		out
	}
}

/// Pushes parameter feedback from the audio thread: wait-free, never
/// allocates; events beyond the ring's capacity are dropped.
pub(crate) struct FeedbackSender {
	ring: Producer<Feedback>,
}

impl FeedbackSender {
	pub fn new(ring: Producer<Feedback>) -> Self {
		Self { ring }
	}

	pub fn send(&mut self, kind: FeedbackKind, index: u32, value: f64) {
		let _ = self.ring.push(Feedback { kind, index, value });
	}
}

/// The in-process side of an editor handle: the instance key on the plugin
/// main thread.
pub(crate) struct LocalEditor {
	pub format: PluginFormat,
	pub key: u64,
	pub shared: Arc<EditorShared>,
}

impl LocalEditor {
	fn error(&self, reason: impl Into<String>) -> PluginError {
		PluginError::Editor {
			id: self.shared.plugin_id.clone(),
			reason: reason.into(),
		}
	}

	fn owner(&self) -> Owner {
		match self.format {
			PluginFormat::Clap => Owner::Clap(self.key),
			PluginFormat::Vst3 => Owner::Vst3(self.key),
		}
	}

	pub fn open(&self, title: &str, focus: bool) -> Result<(), PluginError> {
		let (format, key, title) = (self.format, self.key, title.to_string());
		// AppKit starts in a job of its own: the next job waits for the main
		// thread to switch to the application's loop, so the plugin creates
		// its GUI in a running application, as in any other host. This is
		// also where an in-process instance learns it has no editors.
		#[cfg(target_os = "macos")]
		crate::main_thread::run_on_main(move |main| {
			// A CLAP plugin without a GUI says so in the open job, without
			// AppKit being started for it.
			if format == PluginFormat::Clap && !crate::clap::editor::has_gui(main, key) {
				return Ok(());
			}
			main.gui.display().map(|_| ())
		})?
		.map_err(|e| self.error(e))?;
		#[cfg(target_os = "macos")]
		let owner = self.owner();
		let result = crate::main_thread::run_on_main(move |main| {
			#[cfg(target_os = "macos")]
			cancel_pending_close(main, owner);
			match format {
				PluginFormat::Clap => crate::clap::editor::open(main, key, &title, focus),
				PluginFormat::Vst3 => crate::vst3::editor::open(main, key, &title, focus),
			}
		})?;
		result.map_err(|e| self.error(e))?;
		self.shared.closed.store(false, Ordering::Release);
		self.shared.open.store(true, Ordering::Release);
		Ok(())
	}

	pub fn close(&self) -> Result<(), PluginError> {
		let owner = self.owner();
		crate::main_thread::run_on_main(move |main| close_editor(main, owner, false, false))?;
		self.shared.open.store(false, Ordering::Release);
		Ok(())
	}

	pub fn save_state(&self) -> Result<Option<Vec<u8>>, PluginError> {
		let (format, key) = (self.format, self.key);
		crate::main_thread::run_on_main(move |main| match format {
			PluginFormat::Clap => crate::clap::editor::save_state(main, key),
			PluginFormat::Vst3 => main
				.vst3
				.instances
				.get(&key)
				.and_then(|p| p.save_state_synced()),
		})
	}
}

enum Link {
	Local(LocalEditor),
	Sandboxed(crate::sandbox::EditorLink),
}

/// A handle to one plugin instance's editor, usable from any thread (not the
/// audio thread: every call may block on the plugin main thread or the
/// sandbox process). Clones share the same editor.
#[derive(Clone)]
pub struct PluginEditor(Arc<Link>);

impl std::fmt::Debug for PluginEditor {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("PluginEditor")
			.field("plugin", &self.plugin_id())
			.field("open", &self.is_open())
			.finish()
	}
}

impl PluginEditor {
	pub(crate) fn local(editor: LocalEditor) -> Self {
		Self(Arc::new(Link::Local(editor)))
	}

	pub(crate) fn sandboxed(link: crate::sandbox::EditorLink) -> Self {
		Self(Arc::new(Link::Sandboxed(link)))
	}

	pub fn plugin_id(&self) -> &str {
		match &*self.0 {
			Link::Local(l) => &l.shared.plugin_id,
			Link::Sandboxed(s) => s.plugin_id(),
		}
	}

	/// Opens (or raises) the editor window titled `title`. Fails with an
	/// actionable message when the plugin has no GUI, no supported windowing
	/// API, or no X server is reachable.
	pub fn open(&self, title: &str) -> Result<(), PluginError> {
		match &*self.0 {
			Link::Local(l) => l.open(title, true),
			Link::Sandboxed(s) => s.open(title, true),
		}
	}

	/// [`Self::open`] for an editor the host brings back on its own, such as
	/// the one of an instance that replaces another whose editor was open:
	/// where the window system lets the host choose (macOS, where the window
	/// belongs to the plugin's process), the window appears in front without
	/// taking the keyboard from the application the user is working in.
	pub fn restore(&self, title: &str) -> Result<(), PluginError> {
		match &*self.0 {
			Link::Local(l) => l.open(title, false),
			Link::Sandboxed(s) => s.open(title, false),
		}
	}

	/// Closes the editor (destroys the plugin's view). No-op when closed.
	pub fn close(&self) -> Result<(), PluginError> {
		match &*self.0 {
			Link::Local(l) => l.close(),
			Link::Sandboxed(s) => s.close(),
		}
	}

	/// Whether the editor is open (as far as the last open/close/poll knows).
	pub fn is_open(&self) -> bool {
		match &*self.0 {
			Link::Local(l) => l.shared.open.load(Ordering::Acquire),
			Link::Sandboxed(s) => s.is_open(),
		}
	}

	/// Parameter edits, state changes and closes since the last poll. A lost
	/// sandbox process reports [`EditorEvent::Closed`] once (if an editor was
	/// open).
	pub fn poll(&self) -> Vec<EditorEvent> {
		match &*self.0 {
			Link::Local(l) => l.shared.drain(),
			Link::Sandboxed(s) => s.poll(),
		}
	}

	/// The live instance's state (as `Processor::save_state` would return it),
	/// including changes made in the editor. `Ok(None)`: the plugin has no
	/// state to save.
	pub fn save_state(&self) -> Result<Option<Vec<u8>>, PluginError> {
		match &*self.0 {
			Link::Local(l) => l.save_state(),
			Link::Sandboxed(s) => s.save_state(),
		}
	}
}

// ------------------------------------------------------- main thread loop

use crate::main_thread::{MainState, Owner};

/// One main-thread service round: window events, then every instance's GUI
/// requests, timers and edits.
pub(crate) fn service(main: &mut MainState) {
	#[cfg(target_os = "macos")]
	finish_pending_closes(main);
	#[cfg(any(unix, windows))]
	service_windows(main);
	crate::clap::editor::service(main);
	crate::vst3::editor::service(main);
}

#[cfg(any(unix, windows))]
fn service_windows(main: &mut MainState) {
	let Some(display) = main.gui.connected() else {
		return;
	};
	let events = match display.events() {
		Ok(events) => events,
		Err(_) => {
			// The X server went away: every embedded editor is gone.
			let windows: Vec<(WindowId, Owner)> = main.gui.windows.drain().collect();
			main.gui.forget_display();
			windows
				.into_iter()
				.map(|(w, _)| (w, WindowEvent::Destroyed))
				.collect()
		}
	};
	for (window, event) in events {
		match main.gui.windows.get(&window).copied() {
			Some(Owner::Clap(key)) => crate::clap::editor::window_event(main, key, event),
			Some(Owner::Vst3(key)) => crate::vst3::editor::window_event(main, key, event),
			None => {}
		}
	}
}

/// Tears down the editor of `owner` (no-op without one). `by_user`: the user
/// or the plugin closed it, so the host is told with [`EditorEvent::Closed`];
/// `gone`: what would be torn down no longer exists (CLAP: the plugin
/// destroyed its GUI itself; VST3: our window was destroyed).
///
/// On macOS the teardown waits while a nested user-interface loop runs on
/// the main thread (a modal dialog, a sheet, a menu of the plugin): the code
/// that started it is further up the stack, inside the very views this would
/// free. The caller is not kept waiting: to the host the editor is closed
/// either way (it stopped polling it), and opening it again cancels the wait.
pub(crate) fn close_editor(main: &mut MainState, owner: Owner, by_user: bool, gone: bool) {
	#[cfg(target_os = "macos")]
	if main.gui.connected().is_some_and(|d| d.nested_ui()) {
		match main.gui.pending_close.iter_mut().find(|p| p.owner == owner) {
			Some(pending) => {
				pending.by_user |= by_user;
				pending.gone |= gone;
			}
			None => main
				.gui
				.pending_close
				.push(crate::main_thread::PendingClose {
					owner,
					by_user,
					gone,
				}),
		}
		return;
	}
	finish_close(main, owner, by_user, gone);
}

fn finish_close(main: &mut MainState, owner: Owner, by_user: bool, gone: bool) {
	match owner {
		Owner::Clap(key) => crate::clap::editor::finish_close(main, key, by_user, gone),
		Owner::Vst3(key) => crate::vst3::editor::finish_close(main, key, by_user, gone),
	}
}

/// An editor is opened while its close is still put off: the close is
/// dropped and the editor kept, unless there is nothing left to keep (the
/// plugin destroyed its GUI itself), in which case only our side is cleaned
/// up now, silently: to the host this editor was closed and is opened again.
#[cfg(target_os = "macos")]
fn cancel_pending_close(main: &mut MainState, owner: Owner) {
	let (cancelled, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut main.gui.pending_close)
		.into_iter()
		.partition(|p| p.owner == owner);
	main.gui.pending_close = kept;
	if cancelled.iter().any(|p| p.gone) {
		finish_close(main, owner, false, true);
	}
}

/// Shows an editor window. Without `focus` (macOS) it does not take the
/// keyboard or bring its process forward.
#[cfg(any(unix, windows))]
pub(crate) fn show_window(display: &platform::Display, window: WindowId, focus: bool) {
	#[cfg(target_os = "macos")]
	if !focus {
		display.show_behind_the_keyboard(window);
		return;
	}
	let _ = focus;
	display.show(window);
}

/// Runs the teardowns [`close_editor`] put off, once no nested loop is left.
#[cfg(target_os = "macos")]
fn finish_pending_closes(main: &mut MainState) {
	if main.gui.pending_close.is_empty() || main.gui.connected().is_some_and(|d| d.nested_ui()) {
		return;
	}
	for pending in std::mem::take(&mut main.gui.pending_close) {
		finish_close(main, pending.owner, pending.by_user, pending.gone);
	}
}

/// When the next plugin timer is due.
pub(crate) fn next_deadline(main: &MainState) -> Option<std::time::Instant> {
	[
		crate::clap::editor::next_deadline(&main.clap),
		crate::vst3::editor::next_deadline(&main.vst3),
	]
	.into_iter()
	.flatten()
	.min()
}

/// Descriptors the main thread waits on besides its wake-up pipe: the X11
/// connection and every fd plugins registered.
#[cfg(unix)]
pub(crate) fn collect_fds(
	main: &MainState,
	fds: &mut Vec<libc::pollfd>,
	owners: &mut Vec<FdOwner>,
) {
	#[cfg(all(unix, not(target_os = "macos")))]
	if let Some(d) = main.gui.connected() {
		fds.push(libc::pollfd {
			fd: d.fd(),
			events: libc::POLLIN,
			revents: 0,
		});
		owners.push(FdOwner::Display);
	}
	let mut plugin_owners = Vec::new();
	crate::clap::editor::collect_fds(&main.clap, fds, &mut plugin_owners);
	crate::vst3::editor::collect_fds(&main.vst3, fds, &mut plugin_owners);
	owners.extend(plugin_owners.into_iter().map(FdOwner::Plugin));
}

/// Who asked for an fd to be watched.
#[derive(Debug, Clone, Copy)]
pub(crate) enum FdOwner {
	/// The X11 connection (its events are read by the next service round).
	#[cfg(not(target_os = "macos"))]
	Display,
	Plugin(Owner),
}

/// Hands ready descriptors to the plugins that registered them.
#[cfg(unix)]
pub(crate) fn dispatch_fds(main: &mut MainState, ready: &[(i32, i16, FdOwner)]) {
	for &(fd, revents, owner) in ready {
		match owner {
			#[cfg(not(target_os = "macos"))]
			FdOwner::Display => {}
			FdOwner::Plugin(Owner::Clap(key)) => crate::clap::editor::on_fd(main, key, fd, revents),
			FdOwner::Plugin(Owner::Vst3(key)) => crate::vst3::editor::on_fd(main, key, fd),
		}
	}
}

/// Window positions remembered per plugin id for the life of this process
/// (phase 11's title strip: "put it back where I left it" within a session).
#[cfg(any(unix, windows))]
static LAST_POSITION: std::sync::LazyLock<Mutex<HashMap<String, (i32, i32)>>> =
	std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

#[cfg(any(unix, windows))]
pub(crate) fn remembered_position(plugin_id: &str) -> Option<(i32, i32)> {
	LAST_POSITION
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.get(plugin_id)
		.copied()
}

#[cfg(any(unix, windows))]
pub(crate) fn remember_position(plugin_id: &str, pos: (i32, i32)) {
	LAST_POSITION
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.insert(plugin_id.to_string(), pos);
}

/// Height in pixels of the host-drawn title strip on top of every embedded
/// editor window: the X11 window reported by [`find_window`] (and seen by a
/// window manager) is the plugin's content size plus this. `0` on OSes
/// without the strip (Windows and macOS draw their own title bar around the
/// content).
#[cfg(all(unix, not(target_os = "macos")))]
pub const TITLE_STRIP_HEIGHT: u32 = geometry::STRIP_HEIGHT;
#[cfg(not(all(unix, not(target_os = "macos"))))]
pub const TITLE_STRIP_HEIGHT: u32 = 0;

/// Whether plugin editors can be shown on this OS at all (on macOS: for
/// sandboxed instances).
pub const EDITORS_SUPPORTED: bool = cfg!(any(unix, windows));

/// Why editors cannot be shown here (other OSes).
#[cfg(not(any(unix, windows)))]
pub(crate) const UNSUPPORTED: &str = "plugin editor windows are only implemented on Linux (X11/XWayland), Windows and \
	 macOS so far; use the generic parameter controls instead";

/// The size of the top-level editor window titled exactly `title` (on the X
/// server of `$DISPLAY`, or on the Windows desktop), or `None` when there is
/// none. For tests and diagnostics; `Err` without an X server. On macOS only
/// windows of the calling process are found, from its main thread: the
/// windows of sandboxed plugins belong to other processes.
pub fn find_window(title: &str) -> Result<Option<(u32, u32)>, String> {
	#[cfg(any(unix, windows))]
	{
		platform::find_window_titled(title)
	}
	#[cfg(not(any(unix, windows)))]
	{
		let _ = title;
		Err(UNSUPPORTED.into())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn feedback_becomes_events_in_order() {
		let (shared, tx) = EditorShared::new("p", vec!["10".into(), "20".into()]);
		let mut tx = FeedbackSender::new(tx);
		tx.send(FeedbackKind::Begin, 1, 0.0);
		tx.send(FeedbackKind::Value, 1, 0.25);
		tx.send(FeedbackKind::Value, 7, 1.0);
		tx.send(FeedbackKind::End, 1, 0.0);
		shared.push(EditorEvent::Value {
			param: "10".into(),
			value: 3.0,
		});
		shared.dirty.store(true, Ordering::Release);
		shared.open.store(true, Ordering::Release);
		shared.closed.store(true, Ordering::Release);
		let events = shared.drain();
		assert_eq!(
			events,
			vec![
				EditorEvent::GestureBegin { param: "20".into() },
				EditorEvent::Value {
					param: "20".into(),
					value: 0.25
				},
				EditorEvent::GestureEnd { param: "20".into() },
				EditorEvent::Value {
					param: "10".into(),
					value: 3.0
				},
				EditorEvent::StateChanged,
				EditorEvent::Closed,
			]
		);
		assert!(!shared.open.load(Ordering::Acquire));
		assert!(shared.drain().is_empty());
	}

	#[test]
	fn feedback_ring_drops_instead_of_growing() {
		let (shared, tx) = EditorShared::new("p", vec!["0".into()]);
		let mut tx = FeedbackSender::new(tx);
		for i in 0..FEEDBACK_CAPACITY + 10 {
			tx.send(FeedbackKind::Value, 0, i as f64);
		}
		assert_eq!(shared.drain().len(), FEEDBACK_CAPACITY);
	}

	#[test]
	fn events_serialize_with_a_kind_tag() {
		let json = serde_json::to_string(&EditorEvent::Value {
			param: "3".into(),
			value: 0.5,
		})
		.unwrap();
		assert_eq!(json, r#"{"kind":"value","param":"3","value":0.5}"#);
		let back: EditorEvent = serde_json::from_str(&json).unwrap();
		assert_eq!(
			back,
			EditorEvent::Value {
				param: "3".into(),
				value: 0.5
			}
		);
	}
}
