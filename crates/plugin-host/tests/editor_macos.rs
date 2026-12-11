//! Plugin editors in real AppKit windows. On macOS an editor lives in the
//! sandbox process of its plugin, so each test looks at it from three sides:
//! - the host API (`PluginEditor`: scripted edits, close events);
//! - the window server, asked from this process about the windows of the
//!   sandbox process (`CGWindowListCopyWindowInfo`: owner, layer and bounds
//!   need no screen-recording permission);
//! - the plugin itself: the scripted test editors report what they see from
//!   the inside to `$CADENZA_TEST_GUI_REPORT/<pid>.txt` (the main thread, the
//!   running application, events dispatched to their view, the sizes the
//!   host passes on; see `test-plugins/examples/support/cocoa.rs`).
//!
//! The windows are small and close again within seconds. The last test opens
//! the editors of installed plugins (Surge XT) and is ignored by default:
//! `cargo test -p cadenza-plugin-host --test editor_macos -- --ignored --nocapture`.

#![cfg(target_os = "macos")]

mod common;

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::{Duration, Instant};

use cadenza_dsp::{Processor, Transport};
use cadenza_plugin_host::scanner::scan_in_subprocess;
use cadenza_plugin_host::{
	EditorEvent, PluginDescriptor, PluginEditor, ProcessMode, SandboxOptions, SandboxedProcessor,
	instantiate_sandboxed,
};
use common::{gui_descriptor, sandbox_exe, sandbox_options, scanner, vst3_gain_descriptor};
use objc2_core_foundation::{CFDictionary, CFNumber, CFString, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
	CGRectMakeWithDictionaryRepresentation, CGWindowListCopyWindowInfo, CGWindowListOption,
	kCGNullWindowID, kCGWindowBounds, kCGWindowLayer, kCGWindowOwnerPID,
};

const SR: f32 = 48_000.0;
const BLOCK: usize = 256;

/// `close` and `nest` of the scripted CLAP editor.
const CLOSE: usize = 1;
const NEST: usize = 2;

/// The tallest title bar a window may add to the plugin's view.
const MAX_TITLE_BAR: f64 = 60.0;

fn report_dir() -> PathBuf {
	Path::new(env!("CARGO_TARGET_TMPDIR"))
		.join(format!("cadenza-gui-report-{}", std::process::id()))
}

/// The scripted editors embed a real view and report to [`report_dir`].
fn setup() {
	static ONCE: Once = Once::new();
	ONCE.call_once(|| {
		// Not the reports of an earlier process with the same id.
		let _ = std::fs::remove_dir_all(report_dir());
		std::fs::create_dir_all(report_dir()).unwrap();
		// SAFETY: set once, before any test of this file starts a sandbox
		// process (the only reader of the environment besides this block).
		unsafe {
			std::env::set_var("CADENZA_TEST_GUI_EMBED", "1");
			std::env::set_var("CADENZA_TEST_GUI_REPORT", report_dir());
		}
	});
}

fn sandboxed(
	desc: &PluginDescriptor,
	options: SandboxOptions,
) -> (SandboxedProcessor, PluginEditor, u32) {
	setup();
	let p = instantiate_sandboxed(desc, SR, BLOCK, None, ProcessMode::Realtime, options).unwrap();
	let editor = p.editor();
	let pid = p.pid().expect("a live sandbox process");
	(p, editor, pid)
}

/// What the editor in process `pid` reported so far.
fn report(pid: u32) -> Vec<String> {
	std::fs::read_to_string(report_dir().join(format!("{pid}.txt")))
		.map(|text| text.lines().map(str::to_string).collect())
		.unwrap_or_default()
}

fn count(pid: u32, line: &str) -> usize {
	report(pid).iter().filter(|l| *l == line).count()
}

/// Sizes (in points, title bar included) of the normal windows process `pid`
/// has on screen.
fn windows_of(pid: u32) -> Vec<(f64, f64)> {
	let Some(list) = CGWindowListCopyWindowInfo(
		CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
		kCGNullWindowID,
	) else {
		return Vec::new();
	};
	let mut found = Vec::new();
	for i in 0..list.count() {
		// SAFETY: an index in bounds; the list holds one dictionary per
		// window, which it keeps alive.
		let Some(info) = (unsafe { list.value_at_index(i).cast::<CFDictionary>().as_ref() }) else {
			continue;
		};
		let value = |key: &CFString| {
			// SAFETY: a string key of this dictionary.
			unsafe { info.value(std::ptr::from_ref(key).cast::<c_void>()) }
		};
		let number = |key: &CFString| {
			// SAFETY: the documented type of the values asked for.
			unsafe { value(key).cast::<CFNumber>().as_ref() }.and_then(CFNumber::as_i64)
		};
		// SAFETY: immutable constants of CoreGraphics.
		let (owner, layer, bounds) =
			unsafe { (kCGWindowOwnerPID, kCGWindowLayer, kCGWindowBounds) };
		if number(owner) != Some(i64::from(pid)) || number(layer) != Some(0) {
			continue;
		}
		let mut rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(0.0, 0.0));
		// SAFETY: the bounds are a dictionary representation of a rectangle
		// (or missing: null); `rect` is a valid out-parameter.
		let bounds = unsafe { value(bounds).cast::<CFDictionary>().as_ref() };
		if unsafe { CGRectMakeWithDictionaryRepresentation(bounds, &mut rect) } {
			found.push((rect.size.width, rect.size.height));
		}
	}
	found
}

/// A window whose content area is `width` x `height` under a title bar.
fn frames(size: (f64, f64), width: f64, height: f64) -> bool {
	size.0 == width && size.1 >= height && size.1 <= height + MAX_TITLE_BAR
}

fn transport() -> Transport {
	Transport {
		bpm: 120.0,
		playing: true,
		beat_position: 0.0,
		..Default::default()
	}
}

/// Runs silent blocks (about realtime), collecting editor events into
/// `events`, until `done` or for `time` (`false`: it ran out).
fn run(
	p: &mut dyn Processor,
	editor: &PluginEditor,
	events: &mut Vec<EditorEvent>,
	time: Duration,
	mut done: impl FnMut(&[EditorEvent]) -> bool,
) -> bool {
	let started = Instant::now();
	let (mut l, mut r) = (vec![0.0f32; BLOCK], vec![0.0f32; BLOCK]);
	loop {
		if done(events) {
			return true;
		}
		if started.elapsed() >= time {
			return false;
		}
		l.fill(0.0);
		r.fill(0.0);
		p.process(&mut l, &mut r, &[], &transport());
		events.extend(editor.poll());
		std::thread::sleep(Duration::from_secs_f32(BLOCK as f32 / SR));
	}
}

/// Keeps the plugin running until `done`; panics with the editor's report
/// and windows if that takes more than `seconds`.
fn wait(
	p: &mut SandboxedProcessor,
	editor: &PluginEditor,
	events: &mut Vec<EditorEvent>,
	seconds: u64,
	what: &str,
	mut done: impl FnMut(&[EditorEvent]) -> bool,
) {
	let pid = p.pid();
	if !run(p, editor, events, Duration::from_secs(seconds), &mut done) {
		let (report, windows) = pid
			.map(|pid| (report(pid), windows_of(pid)))
			.unwrap_or_default();
		panic!(
			"timed out waiting for {what}\nevents: {events:?}\nreport: {report:#?}\nwindows: {windows:?}\ncrash: {:?}",
			p.crashed()
		);
	}
}

fn wait_report(
	p: &mut SandboxedProcessor,
	editor: &PluginEditor,
	events: &mut Vec<EditorEvent>,
	pid: u32,
	line: &str,
	times: usize,
) {
	wait(
		p,
		editor,
		events,
		15,
		&format!("the editor to report '{line}' {times}x"),
		|_| count(pid, line) >= times,
	);
}

fn wait_windows(
	p: &mut SandboxedProcessor,
	editor: &PluginEditor,
	events: &mut Vec<EditorEvent>,
	pid: u32,
	what: &str,
	want: impl Fn(&[(f64, f64)]) -> bool,
) {
	wait(p, editor, events, 15, what, |_| want(&windows_of(pid)));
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

/// Opens the scripted editor and follows its whole script: the plugin's edit
/// arrives, the process is an accessory application running its loop on the
/// main thread, the window is on screen with the plugin's size, events reach
/// the plugin's view, and a user resize of the window reaches the plugin.
/// `round`: how many times this instance's editor went through it.
fn scripted_round(
	p: &mut SandboxedProcessor,
	editor: &PluginEditor,
	pid: u32,
	title: &str,
	round: usize,
) -> Vec<EditorEvent> {
	let mut events = Vec::new();
	editor.open(title).unwrap();
	assert!(editor.is_open());
	wait(p, editor, &mut events, 15, "the scripted edit", |e| {
		e.contains(&EditorEvent::GestureEnd { param: "0".into() })
	});
	check_scripted(&events);
	// Seen by the plugin when the host handed it the parent view.
	for line in [
		"main_thread=true",
		"policy=accessory",
		"parent_flipped=false",
		"app_running=true",
		// The window follows the resize the plugin asks for.
		"window_visible=true",
		"content=320x240",
		// The application loop dispatches events to the plugin's view.
		"mouse_down=true",
		"app_event=true",
		// The user resizes the window: the host passes the size on.
		"host_resize=360x280",
	] {
		// `app_running` is reported once per view, as everything else.
		wait_report(p, editor, &mut events, pid, line, round);
	}
	wait_windows(p, editor, &mut events, pid, "one 360x280 window", |w| {
		w.len() == 1 && frames(w[0], 360.0, 280.0)
	});
	assert_eq!(count(pid, "removed=true"), round - 1);
	events
}

fn closed(events: &[EditorEvent]) -> usize {
	events.iter().filter(|e| **e == EditorEvent::Closed).count()
}

#[test]
fn scripted_clap_editor_opens_in_the_sandbox_process() {
	let (mut p, editor, pid) = sandboxed(gui_descriptor(), sandbox_options());
	// Nothing of AppKit before the first editor.
	let mut events = Vec::new();
	run(
		&mut p,
		&editor,
		&mut events,
		Duration::from_millis(300),
		|_| false,
	);
	assert!(windows_of(pid).is_empty());
	assert!(report(pid).is_empty());

	scripted_round(&mut p, &editor, pid, "Cadenza Test GUI — embedded", 1);
	// The control of `a_restored_editor_does_not_take_the_keyboard`: `true`
	// here shows that this system lets a focused open activate the process.
	println!(
		"focused open: {:?}",
		report(pid)
			.iter()
			.find(|l| l.starts_with("active_at_show="))
	);
	// An unbundled helper: plugins see no host bundle to mistake it for.
	assert_eq!(count(pid, "bundle_id="), 1, "{:?}", report(pid));
	assert_eq!(count(pid, "running_app_bundle_id="), 1, "{:?}", report(pid));

	// Opening again only raises (and retitles) the same window.
	editor.open("Cadenza Test GUI — renamed").unwrap();
	run(
		&mut p,
		&editor,
		&mut events,
		Duration::from_millis(300),
		|_| false,
	);
	assert_eq!(windows_of(pid).len(), 1);
	assert_eq!(count(pid, "main_thread=true"), 1);

	// The host closes the editor: the window goes, the plugin's view with it.
	editor.close().unwrap();
	assert!(!editor.is_open());
	wait_windows(
		&mut p,
		&editor,
		&mut events,
		pid,
		"the window to close",
		|w| w.is_empty(),
	);
	wait_report(&mut p, &editor, &mut events, pid, "removed=true", 1);
	assert_eq!(
		closed(&events),
		0,
		"host closes are not reported: {events:?}"
	);

	// A second editor in the same (already running) application, closed with
	// the window's close button this time: reported to the host, once.
	let mut events = scripted_round(&mut p, &editor, pid, "Cadenza Test GUI — again", 2);
	p.set_param(CLOSE, 1.0);
	wait(&mut p, &editor, &mut events, 15, "the close button", |e| {
		closed(e) > 0
	});
	wait_windows(
		&mut p,
		&editor,
		&mut events,
		pid,
		"the window to close",
		|w| w.is_empty(),
	);
	wait_report(&mut p, &editor, &mut events, pid, "removed=true", 2);
	run(
		&mut p,
		&editor,
		&mut events,
		Duration::from_millis(300),
		|_| false,
	);
	assert_eq!(closed(&events), 1, "{events:?}");
	assert!(!editor.is_open());
	assert_eq!(count(pid, "destroyed_while_nested=true"), 0);
	assert!(p.crashed().is_none(), "{:?}", p.crashed());

	// Dropping the instance with an editor open ends the process, window
	// included.
	p.set_param(CLOSE, 0.0);
	run(
		&mut p,
		&editor,
		&mut events,
		Duration::from_millis(100),
		|_| false,
	);
	editor.open("Cadenza Test GUI — dropped").unwrap();
	wait_windows(&mut p, &editor, &mut events, pid, "the third window", |w| {
		w.len() == 1
	});
	drop(p);
	let started = Instant::now();
	while !windows_of(pid).is_empty() {
		assert!(
			started.elapsed() < Duration::from_secs(10),
			"the window outlived its instance"
		);
		std::thread::sleep(Duration::from_millis(50));
	}
}

#[test]
fn scripted_vst3_editor_opens_in_the_sandbox_process() {
	let (mut p, editor, pid) = sandboxed(vst3_gain_descriptor(), sandbox_options());
	let mut events = scripted_round(&mut p, &editor, pid, "Cadenza Test Gain — embedded", 1);
	// The edit reached the processor: it is part of the live state.
	assert!(editor.save_state().unwrap().is_some_and(|s| !s.is_empty()));
	editor.close().unwrap();
	wait_windows(
		&mut p,
		&editor,
		&mut events,
		pid,
		"the window to close",
		|w| w.is_empty(),
	);
	wait_report(&mut p, &editor, &mut events, pid, "removed=true", 1);
	assert_eq!(closed(&events), 0, "{events:?}");
	assert!(p.crashed().is_none(), "{:?}", p.crashed());
}

/// Opens the scripted CLAP editor and has it start a nested run loop from an
/// event handler, as a plugin's modal dialog does.
fn nested(title: &str) -> (SandboxedProcessor, PluginEditor, u32, Vec<EditorEvent>) {
	let (mut p, editor, pid) = sandboxed(gui_descriptor(), sandbox_options());
	let mut events = scripted_round(&mut p, &editor, pid, title, 1);
	p.set_param(NEST, 1.0);
	wait_report(&mut p, &editor, &mut events, pid, "nested=begin", 1);
	(p, editor, pid, events)
}

/// The nested loop ran its full time and found its view where it was.
const NESTED_END: &str = "nested=end in_window=true";

/// The host only ever stops the main run loop to hand it over to an
/// application that is not running yet: never under a plugin's modal loop.
fn check_nest_stops(pid: u32) {
	let report = report(pid);
	let stops: Vec<_> = report
		.iter()
		.filter(|l| l.starts_with("nest_stops="))
		.collect();
	println!("{stops:?}");
	assert_eq!(stops.len(), 1, "{report:#?}");
	assert!(stops[0].ends_with("app_running=true"), "{report:#?}");
}

/// A host close that arrives while a plugin runs a modal loop from inside
/// its editor answers at once, but the editor is only torn down when that
/// loop has returned: the plugin's code is still on the stack.
#[test]
fn closing_waits_for_a_plugin_modal_loop() {
	let (mut p, editor, pid, mut events) = nested("Cadenza Test GUI — modal");
	let started = Instant::now();
	editor.close().unwrap();
	assert!(
		started.elapsed() < Duration::from_secs(1),
		"the close waited for the modal loop: {:?}",
		started.elapsed()
	);
	assert!(!editor.is_open());
	// Still inside the loop: nothing was destroyed, the window is still there.
	let windows = windows_of(pid);
	let seen = report(pid);
	assert!(
		!seen.iter().any(|l| l.starts_with("nested=end")),
		"the close did not arrive during the modal loop, so this run proves nothing: {seen:#?}"
	);
	assert!(!seen.iter().any(|l| l == "removed=true"), "{seen:#?}");
	assert_eq!(windows.len(), 1, "{windows:?}");
	wait_report(&mut p, &editor, &mut events, pid, NESTED_END, 1);
	check_nest_stops(pid);
	wait_report(&mut p, &editor, &mut events, pid, "removed=true", 1);
	wait_windows(
		&mut p,
		&editor,
		&mut events,
		pid,
		"the window to close",
		|w| w.is_empty(),
	);
	let report = report(pid);
	let at = |line: &str| report.iter().position(|l| l == line).unwrap();
	assert!(at(NESTED_END) < at("removed=true"), "{report:#?}");
	assert_eq!(count(pid, "destroyed_while_nested=true"), 0);
	assert_eq!(closed(&events), 0, "{events:?}");
	assert!(p.crashed().is_none(), "{:?}", p.crashed());

	// The instance is as usable as before.
	p.set_param(NEST, 0.0);
	scripted_round(&mut p, &editor, pid, "Cadenza Test GUI — after modal", 2);
	editor.close().unwrap();
	wait_report(&mut p, &editor, &mut events, pid, "removed=true", 2);
}

/// Opening the editor again while its close is still waiting for the modal
/// loop keeps the editor (the one the plugin is still using).
#[test]
fn reopening_during_a_modal_loop_keeps_the_editor() {
	let (mut p, editor, pid, mut events) = nested("Cadenza Test GUI — modal reopen");
	editor.close().unwrap();
	editor.open("Cadenza Test GUI — modal reopened").unwrap();
	assert!(editor.is_open());
	let seen = report(pid);
	assert!(
		!seen.iter().any(|l| l.starts_with("nested=end")),
		"the reopen did not arrive during the modal loop, so this run proves nothing: {seen:#?}"
	);
	wait_report(&mut p, &editor, &mut events, pid, NESTED_END, 1);
	check_nest_stops(pid);
	// Well past the service rounds that would have run the close.
	run(
		&mut p,
		&editor,
		&mut events,
		Duration::from_millis(500),
		|_| false,
	);
	assert_eq!(count(pid, "removed=true"), 0, "{:?}", report(pid));
	assert_eq!(count(pid, "main_thread=true"), 1, "no second view was made");
	assert_eq!(windows_of(pid).len(), 1);
	assert!(editor.is_open());
	assert_eq!(closed(&events), 0, "{events:?}");

	p.set_param(NEST, 0.0);
	editor.close().unwrap();
	wait_report(&mut p, &editor, &mut events, pid, "removed=true", 1);
	wait_windows(
		&mut p,
		&editor,
		&mut events,
		pid,
		"the window to close",
		|w| w.is_empty(),
	);
	assert!(p.crashed().is_none(), "{:?}", p.crashed());
}

/// An editor the host restores on its own (the engine does after a project
/// reload, in a new sandbox process) shows its window and works like any
/// other, without making its process the active application: the keyboard
/// stays with the window the user is working in.
#[test]
fn a_restored_editor_does_not_take_the_keyboard() {
	let (mut p, editor, pid) = sandboxed(gui_descriptor(), sandbox_options());
	let mut events = Vec::new();
	editor.restore("Cadenza Test GUI — restored").unwrap();
	assert!(editor.is_open());
	wait_report(&mut p, &editor, &mut events, pid, "window_visible=true", 1);
	let seen = report(pid);
	assert!(
		seen.iter().any(|l| l == "active_at_show=false"),
		"{seen:#?}"
	);
	wait_windows(
		&mut p,
		&editor,
		&mut events,
		pid,
		"the restored window",
		|w| w.len() == 1,
	);
	wait(&mut p, &editor, &mut events, 15, "the scripted edit", |e| {
		e.contains(&EditorEvent::GestureEnd { param: "0".into() })
	});
	check_scripted(&events);
	editor.close().unwrap();
	wait_report(&mut p, &editor, &mut events, pid, "removed=true", 1);
	assert!(p.crashed().is_none(), "{:?}", p.crashed());
}

/// Every sandboxed instance has a process, an application and a window of
/// its own.
#[test]
fn editors_of_several_instances_coexist() {
	let (mut a, editor_a, pid_a) = sandboxed(gui_descriptor(), sandbox_options());
	let (mut b, editor_b, pid_b) = sandboxed(vst3_gain_descriptor(), sandbox_options());
	assert_ne!(pid_a, pid_b);
	let (mut events_a, mut events_b) = (Vec::new(), Vec::new());
	editor_a.open("Cadenza coexist — CLAP").unwrap();
	editor_b.open("Cadenza coexist — VST3").unwrap();
	wait_windows(
		&mut a,
		&editor_a,
		&mut events_a,
		pid_a,
		"the CLAP window",
		|w| w.len() == 1,
	);
	wait_windows(
		&mut b,
		&editor_b,
		&mut events_b,
		pid_b,
		"the VST3 window",
		|w| w.len() == 1,
	);
	let edited = |e: &[EditorEvent]| e.contains(&EditorEvent::GestureEnd { param: "0".into() });
	wait(
		&mut a,
		&editor_a,
		&mut events_a,
		15,
		"the CLAP edit",
		edited,
	);
	wait(
		&mut b,
		&editor_b,
		&mut events_b,
		15,
		"the VST3 edit",
		edited,
	);
	editor_a.close().unwrap();
	wait_windows(
		&mut a,
		&editor_a,
		&mut events_a,
		pid_a,
		"the CLAP window to close",
		|w| w.is_empty(),
	);
	assert!(editor_b.is_open());
	assert_eq!(windows_of(pid_b).len(), 1);
	editor_b.close().unwrap();
	wait_windows(
		&mut b,
		&editor_b,
		&mut events_b,
		pid_b,
		"the VST3 window to close",
		|w| w.is_empty(),
	);
}

/// A copy of the sandbox executable inside an application bundle made like
/// the released `Cadenza.app` (its real `Info.plist`), in `Contents/<folder>`.
fn bundled_sandbox(name: &str, folder: &str) -> PathBuf {
	let contents = Path::new(env!("CARGO_TARGET_TMPDIR"))
		.join(format!("{name}-{}.app", std::process::id()))
		.join("Contents");
	// A fresh copy: a signed executable is never rewritten in place.
	if let Some(bundle) = contents.parent() {
		let _ = std::fs::remove_dir_all(bundle);
	}
	let dir = contents.join(folder);
	std::fs::create_dir_all(&dir).unwrap();
	let plist = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/macos/Info.plist");
	let plist = std::fs::read_to_string(plist).unwrap();
	assert!(plist.contains("dev.cadenza.app"));
	std::fs::write(
		contents.join("Info.plist"),
		plist.replace("@VERSION@", "0.0.0"),
	)
	.unwrap();
	let exe = dir.join("cadenza-plugin-sandbox");
	std::fs::copy(sandbox_exe(), &exe).unwrap();
	exe
}

/// Opens the scripted editor in the sandbox `executable` and returns what it
/// reported about the identity of its process.
fn identity(executable: PathBuf) -> Vec<String> {
	let options = SandboxOptions {
		executable: Some(executable),
		..sandbox_options()
	};
	let (mut p, editor, pid) = sandboxed(gui_descriptor(), options);
	let mut events = Vec::new();
	editor.open("Cadenza Test GUI — bundled").unwrap();
	wait_report(&mut p, &editor, &mut events, pid, "app_running=true", 1);
	wait_report(&mut p, &editor, &mut events, pid, "window_visible=true", 1);
	editor.close().unwrap();
	wait_report(&mut p, &editor, &mut events, pid, "removed=true", 1);
	assert!(p.crashed().is_none(), "{:?}", p.crashed());
	report(pid)
}

/// The released layout: in `Cadenza.app/Contents/Helpers` the sandbox is not
/// the bundle's application. It gets no bundle identifier (plugins that key
/// behaviour or licences on the host's see an unbundled host, as with every
/// development build) and no second Dock icon; its editors work the same.
#[test]
fn the_helper_of_the_app_bundle_has_no_bundle_identity() {
	let report = identity(bundled_sandbox("cadenza-helper-layout", "Helpers"));
	let has = |line: &str| report.iter().any(|l| l == line);
	assert!(has("bundle_id="), "{report:#?}");
	assert!(has("running_app_bundle_id="), "{report:#?}");
	assert!(has("policy=accessory"), "{report:#?}");

	// The control: next to the app's executable the same binary *is* taken
	// for the application, which is what the layout avoids.
	let report = identity(bundled_sandbox("cadenza-app-layout", "MacOS"));
	assert!(
		report.iter().any(|l| l == "bundle_id=dev.cadenza.app"),
		"{report:#?}"
	);
}

fn installed(file: &str, name: &str) -> Option<PluginDescriptor> {
	if !Path::new(file).exists() {
		println!("{file} not installed; skipping");
		return None;
	}
	let found = scan_in_subprocess(&scanner(), Path::new(file), Duration::from_secs(120))
		.unwrap_or_else(|e| panic!("scan of {file} failed: {e:?}"))
		.into_iter()
		.find(|d| d.name == name);
	assert!(found.is_some(), "{file} has no plugin named '{name}'");
	found
}

/// A full-screen capture into `$CADENZA_TEST_SCREENSHOTS`, if set (best
/// effort: evidence for a human, not checked).
fn screenshot(name: &str) {
	let Some(dir) = std::env::var_os("CADENZA_TEST_SCREENSHOTS") else {
		return;
	};
	let file = Path::new(&dir).join(format!("{name}.png"));
	let _ = std::fs::create_dir_all(&dir);
	let status = std::process::Command::new("screencapture")
		.arg("-x")
		.arg(&file)
		.status();
	println!("screenshot {}: {status:?}", file.display());
}

fn real_round(desc: &PluginDescriptor) {
	let label = format!("{} ({})", desc.name, desc.format.as_str());
	let (mut p, editor, pid) = sandboxed(desc, sandbox_options());
	let mut events = Vec::new();
	editor
		.open(&format!("{label} — editor test"))
		.unwrap_or_else(|e| panic!("{label}: {e}"));
	// A real editor: one window, far larger than a title bar.
	wait_windows(
		&mut p,
		&editor,
		&mut events,
		pid,
		"the editor window",
		|w| w.iter().any(|s| s.0 >= 200.0 && s.1 >= 150.0),
	);
	// Long enough for the plugin to lay out and draw.
	run(&mut p, &editor, &mut events, Duration::from_secs(3), |_| {
		false
	});
	let windows = windows_of(pid);
	println!(
		"{label}: sandbox {pid}, windows {windows:?}, {} events",
		events.len()
	);
	screenshot(&label.replace([' ', '(', ')'], "_"));
	assert!(p.crashed().is_none(), "{label}: {:?}", p.crashed());
	assert_eq!(closed(&events), 0, "{label} closed on its own: {events:?}");
	assert!(editor.is_open());
	// The live state can be read while the editor is open.
	editor.save_state().unwrap();

	// Reopening raises the same window; closing removes every window.
	editor.open(&format!("{label} — raised")).unwrap();
	run(
		&mut p,
		&editor,
		&mut events,
		Duration::from_millis(500),
		|_| false,
	);
	assert_eq!(windows_of(pid).len(), windows.len(), "{label}");
	editor.close().unwrap();
	wait_windows(
		&mut p,
		&editor,
		&mut events,
		pid,
		"the editor window to close",
		|w| w.is_empty(),
	);
	// And once more: an editor in the already running application.
	editor.open(&format!("{label} — again")).unwrap();
	wait_windows(
		&mut p,
		&editor,
		&mut events,
		pid,
		"the second editor window",
		|w| w.iter().any(|s| s.0 >= 200.0 && s.1 >= 150.0),
	);
	run(&mut p, &editor, &mut events, Duration::from_secs(1), |_| {
		false
	});
	editor.close().unwrap();
	wait_windows(
		&mut p,
		&editor,
		&mut events,
		pid,
		"the second window to close",
		|w| w.is_empty(),
	);
	// The plugin survived both editors and still processes.
	run(
		&mut p,
		&editor,
		&mut events,
		Duration::from_millis(300),
		|_| false,
	);
	assert!(p.crashed().is_none(), "{label}: {:?}", p.crashed());
	assert_eq!(closed(&events), 0, "{label}: {events:?}");
}

/// Editors of installed plugins (JUCE-based Surge XT, CLAP and VST3). With
/// `CADENZA_TEST_REQUIRE_INSTALLED=1` a missing plugin fails the test
/// instead of skipping it.
#[test]
#[ignore = "opens the editors of installed plugins on the desktop"]
fn installed_plugin_editors_open_and_close() {
	let plugins = [
		installed("/Library/Audio/Plug-Ins/CLAP/Surge XT.clap", "Surge XT"),
		installed("/Library/Audio/Plug-Ins/VST3/Surge XT.vst3", "Surge XT"),
	];
	if std::env::var_os("CADENZA_TEST_REQUIRE_INSTALLED").is_some() {
		assert!(
			plugins.iter().all(Option::is_some),
			"Surge XT (CLAP and VST3) must be installed for this run"
		);
	}
	for desc in plugins.iter().flatten() {
		real_round(desc);
	}
}
