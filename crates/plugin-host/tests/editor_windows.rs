//! Plugin editors in real Win32 windows: the scripted test plugins
//! (`clap_gui` embedded, VST3 test gain) open their editor in a window of
//! ours, which is checked through the window manager (size, the resize the
//! plugin asks for, the close button), while GUI edits and timers run end to
//! end on the plugin main thread's message loop. The windows are small and
//! close again within seconds.

#![cfg(windows)]

mod common;

use std::time::{Duration, Instant};

use cadenza_dsp::{Processor, Transport};
use cadenza_plugin_host::editor::find_window;
use cadenza_plugin_host::{EditorEvent, PluginEditor, ProcessMode, instantiate_with_editor};
use common::{gui_descriptor, vst3_gain_descriptor};
use windows_sys::Win32::UI::WindowsAndMessaging::{
	FindWindowW, GetWindowRect, PostMessageW, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, WM_CLOSE,
};

const SR: f32 = 48_000.0;
const BLOCK: usize = 256;

/// The test plugin then refuses floating windows and embeds a real child.
fn embed() {
	// SAFETY: every test of this file sets the same value, before the plugin
	// of its own instance reads it.
	unsafe { std::env::set_var("CADENZA_TEST_GUI_EMBED", "1") };
}

/// Runs silent blocks (about realtime) for `time`, collecting editor events,
/// until `done` accepts them.
fn run(
	p: &mut dyn Processor,
	editor: &PluginEditor,
	time: Duration,
	done: impl Fn(&[EditorEvent]) -> bool,
) -> Vec<EditorEvent> {
	let started = Instant::now();
	let mut events = Vec::new();
	let (mut l, mut r) = (vec![0.0f32; BLOCK], vec![0.0f32; BLOCK]);
	let t = Transport {
		bpm: 120.0,
		playing: true,
		beat_position: 0.0,
		..Default::default()
	};
	while started.elapsed() < time && !done(&events) {
		l.fill(0.0);
		r.fill(0.0);
		p.process(&mut l, &mut r, &[], &t);
		events.extend(editor.poll());
		std::thread::sleep(Duration::from_secs_f32(BLOCK as f32 / SR));
	}
	events
}

/// Waits until the editor window titled `title` exists (or is gone) and
/// returns its client size.
fn wait_window(title: &str, present: bool) -> Option<(u32, u32)> {
	let started = Instant::now();
	loop {
		let found = find_window(title).unwrap();
		if found.is_some() == present {
			return found;
		}
		assert!(
			started.elapsed() < Duration::from_secs(5),
			"window '{title}' {}",
			if present {
				"never appeared"
			} else {
				"was not closed"
			}
		);
		std::thread::sleep(Duration::from_millis(20));
	}
}

fn handle(title: &str) -> windows_sys::Win32::Foundation::HWND {
	let wide: Vec<u16> = title.encode_utf16().chain([0]).collect();
	// SAFETY: NUL-terminated string that outlives the call.
	let hwnd = unsafe { FindWindowW(std::ptr::null(), wide.as_ptr()) };
	assert!(!hwnd.is_null(), "no window titled '{title}'");
	hwnd
}

fn position(title: &str) -> (i32, i32) {
	let mut rect = windows_sys::Win32::Foundation::RECT::default();
	// SAFETY: a live window and a valid out-parameter.
	assert_ne!(unsafe { GetWindowRect(handle(title), &mut rect) }, 0);
	(rect.left, rect.top)
}

fn scripted(events: &[EditorEvent]) -> bool {
	events.contains(&EditorEvent::GestureEnd { param: "0".into() })
}

fn check_scripted(events: &[EditorEvent]) {
	let begin = events
		.iter()
		.position(|e| *e == EditorEvent::GestureBegin { param: "0".into() })
		.unwrap_or_else(|| panic!("no gesture: {events:?}"));
	match &events[begin + 1] {
		EditorEvent::Value { param, value } => {
			assert_eq!(param, "0");
			assert!((value + 6.0).abs() < 1e-6, "{value}");
		}
		other => panic!("expected the value, got {other:?} in {events:?}"),
	}
	assert_eq!(
		events[begin + 2],
		EditorEvent::GestureEnd { param: "0".into() }
	);
}

/// Opens the scripted editor, checks the window (its client area is the
/// plugin's 300x200 view), the edit and the resize to 320x240 the plugin asks
/// for, then closes it.
fn scripted_round(p: &mut dyn Processor, editor: &PluginEditor, title: &str) {
	editor.open(title).unwrap();
	assert_eq!(wait_window(title, true), Some((300, 200)));
	let events = run(p, editor, Duration::from_secs(5), scripted);
	check_scripted(&events);
	let started = Instant::now();
	while wait_window(title, true) != Some((320, 240)) {
		assert!(
			started.elapsed() < Duration::from_secs(3),
			"the editor window did not follow the plugin's resize request"
		);
		run(p, editor, Duration::from_millis(50), |_| false);
	}
	// Opening again retitles the same window.
	let renamed = format!("{title} (renamed)");
	editor.open(&renamed).unwrap();
	wait_window(&renamed, true);
	assert_eq!(find_window(title).unwrap(), None);
	editor.close().unwrap();
	wait_window(&renamed, false);
	assert!(!editor.is_open());
}

/// The window's close button closes the editor, reported once.
fn close_button_round(p: &mut dyn Processor, editor: &PluginEditor, title: &str) {
	editor.open(title).unwrap();
	wait_window(title, true);
	// SAFETY: posting to a live window of another thread.
	assert_ne!(unsafe { PostMessageW(handle(title), WM_CLOSE, 0, 0) }, 0);
	let events = run(p, editor, Duration::from_secs(5), |e| {
		e.contains(&EditorEvent::Closed)
	});
	assert_eq!(
		events.iter().filter(|e| **e == EditorEvent::Closed).count(),
		1,
		"{events:?}"
	);
	wait_window(title, false);
	assert!(!editor.is_open());
}

#[test]
fn scripted_clap_editor_embeds_into_a_window() {
	embed();
	let (mut p, editor) =
		instantiate_with_editor(gui_descriptor(), SR, BLOCK, None, ProcessMode::Realtime).unwrap();
	scripted_round(p.as_mut(), &editor, "Cadenza Test GUI — embedded");
	close_button_round(p.as_mut(), &editor, "Cadenza Test GUI — close button");
	// Dropping the instance with the editor open removes the window too.
	editor.open("Cadenza Test GUI — dropped").unwrap();
	wait_window("Cadenza Test GUI — dropped", true);
	drop(p);
	wait_window("Cadenza Test GUI — dropped", false);
}

#[test]
fn scripted_vst3_editor_attaches_to_a_window() {
	embed();
	let (mut p, editor) = instantiate_with_editor(
		vst3_gain_descriptor(),
		SR,
		BLOCK,
		None,
		ProcessMode::Realtime,
	)
	.unwrap();
	scripted_round(p.as_mut(), &editor, "Cadenza Test Gain — embedded");
	// The edit reached the processor: it is part of the live state.
	assert!(editor.save_state().unwrap().is_some_and(|s| !s.is_empty()));
	close_button_round(p.as_mut(), &editor, "Cadenza Test Gain — close button");
	editor.open("Cadenza Test Gain — dropped").unwrap();
	wait_window("Cadenza Test Gain — dropped", true);
	drop(p);
	wait_window("Cadenza Test Gain — dropped", false);
}

/// Two editors at once, each in its own window; jobs keep being served while
/// both are open (every `open`/`close`/`save_state` is one).
#[test]
fn editors_of_several_instances_coexist() {
	embed();
	let (mut a, editor_a) =
		instantiate_with_editor(gui_descriptor(), SR, BLOCK, None, ProcessMode::Realtime).unwrap();
	let (mut b, editor_b) = instantiate_with_editor(
		vst3_gain_descriptor(),
		SR,
		BLOCK,
		None,
		ProcessMode::Realtime,
	)
	.unwrap();
	editor_a.open("Cadenza coexist — CLAP").unwrap();
	editor_b.open("Cadenza coexist — VST3").unwrap();
	wait_window("Cadenza coexist — CLAP", true);
	wait_window("Cadenza coexist — VST3", true);
	check_scripted(&run(
		a.as_mut(),
		&editor_a,
		Duration::from_secs(5),
		scripted,
	));
	check_scripted(&run(
		b.as_mut(),
		&editor_b,
		Duration::from_secs(5),
		scripted,
	));
	editor_a.close().unwrap();
	wait_window("Cadenza coexist — CLAP", false);
	assert!(editor_b.is_open());
	wait_window("Cadenza coexist — VST3", true);
	editor_b.close().unwrap();
	wait_window("Cadenza coexist — VST3", false);
}

/// A window moved by another thread stays where it was put, and a host
/// resize does not move it.
#[test]
fn a_moved_window_keeps_its_position_across_resizes() {
	embed();
	let title = "Cadenza Test GUI — moved";
	let (mut p, editor) =
		instantiate_with_editor(gui_descriptor(), SR, BLOCK, None, ProcessMode::Realtime).unwrap();
	editor.open(title).unwrap();
	wait_window(title, true);
	// SAFETY: moving a live window of another thread (sent to its thread,
	// whose message loop must answer).
	assert_ne!(
		unsafe {
			SetWindowPos(
				handle(title),
				std::ptr::null_mut(),
				64,
				48,
				0,
				0,
				SWP_NOSIZE | SWP_NOZORDER,
			)
		},
		0
	);
	assert_eq!(position(title), (64, 48));
	// The plugin's own resize (second timer tick) leaves the position alone.
	let started = Instant::now();
	while wait_window(title, true) != Some((320, 240)) {
		assert!(started.elapsed() < Duration::from_secs(5));
		run(p.as_mut(), &editor, Duration::from_millis(50), |_| false);
	}
	assert_eq!(position(title), (64, 48));
	editor.close().unwrap();
	wait_window(title, false);
}
