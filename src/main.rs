#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod gpu_scale;
mod mic;
mod recorder;
mod settings;

use audio::SystemAudio;
use mic::Microphone;
use std::ffi::c_void;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use gpui::{
    AnyElement, App, Bounds, ClickEvent, Context, ElementId, FontWeight, IntoElement, MouseButton,
    ParentElement, Render, SharedString, Styled, TaskExt, Window, WindowBounds, WindowOptions, div,
    prelude::*, px, rgb, size,
};
use gpui_platform::application;
use recorder::{Codec, Control, Phase, Shared};
use windows_capture::monitor::Monitor;

const PAPER: u32 = 0xF1EDE5;
const PAPER_HI: u32 = 0xF8F5EF;
const PAPER_DIM: u32 = 0xE8E3D9;
const INK: u32 = 0x15171B;
const INK_SOFT: u32 = 0x3F434B;
const MUTED: u32 = 0x77736A;
const FAINT: u32 = 0xAAA49A;
const HAIRLINE: u32 = 0xD6D0C4;
const ACCENT: u32 = 0xDE3A24;
const ACCENT_DEEP: u32 = 0xC22F1B;
const GREEN: u32 = 0x2F8A62;
const AMBER: u32 = 0xB77A1F;

const WINDOW_W: f32 = 720.0;
const BASE_H: f32 = 630.0;
const ROW_H: f32 = 43.0;
const COUNTDOWN: Duration = Duration::from_secs(3);

#[derive(Clone, Copy)]
struct DisplayInfo {
    width: u32,
    height: u32,
    refresh: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResolutionPreset {
    Native,
    Uhd,
    Qhd,
    Fhd,
    Hd,
    Sd,
}

impl ResolutionPreset {
    const ALL: [ResolutionPreset; 6] = [
        ResolutionPreset::Native,
        ResolutionPreset::Uhd,
        ResolutionPreset::Qhd,
        ResolutionPreset::Fhd,
        ResolutionPreset::Hd,
        ResolutionPreset::Sd,
    ];

    fn label(self) -> &'static str {
        match self {
            ResolutionPreset::Native => "Native",
            ResolutionPreset::Uhd => "2160p",
            ResolutionPreset::Qhd => "1440p",
            ResolutionPreset::Fhd => "1080p",
            ResolutionPreset::Hd => "720p",
            ResolutionPreset::Sd => "480p",
        }
    }

    fn from_label(label: &str) -> Self {
        match label {
            "2160p" => ResolutionPreset::Uhd,
            "1440p" => ResolutionPreset::Qhd,
            "1080p" => ResolutionPreset::Fhd,
            "720p" => ResolutionPreset::Hd,
            "480p" => ResolutionPreset::Sd,
            _ => ResolutionPreset::Native,
        }
    }

    fn height(self) -> Option<u32> {
        match self {
            ResolutionPreset::Native => None,
            ResolutionPreset::Uhd => Some(2160),
            ResolutionPreset::Qhd => Some(1440),
            ResolutionPreset::Fhd => Some(1080),
            ResolutionPreset::Hd => Some(720),
            ResolutionPreset::Sd => Some(480),
        }
    }

    fn target(self, display: DisplayInfo) -> (u32, u32) {
        let source_width = display.width.max(2) as f64;
        let source_height = display.height.max(2) as f64;
        match self.height() {
            None => (
                (source_width.round() as u32).max(2) & !1,
                (source_height.round() as u32).max(2) & !1,
            ),
            Some(height) => {
                let width = ((source_width / source_height) * height as f64).round() as u32;
                let even_width = (width.max(2) + 1) & !1;
                (even_width, height)
            }
        }
    }
}

struct RecentFile {
    name: String,
    path: PathBuf,
    size: u64,
}

fn list_recent(directory: &Path) -> Vec<RecentFile> {
    let mut entries: Vec<(SystemTime, RecentFile)> = Vec::new();
    if let Ok(read) = std::fs::read_dir(directory) {
        for entry in read.flatten() {
            let path = entry.path();
            let is_mp4 = path
                .extension()
                .map(|ext| ext.eq_ignore_ascii_case("mp4"))
                .unwrap_or(false);
            if !is_mp4 {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if meta.len() == 0 {
                continue;
            }
            let Ok(modified) = meta.modified() else { continue };
            let Some(name) = path.file_name().map(|name| name.to_string_lossy().into_owned())
            else {
                continue;
            };
            entries.push((
                modified,
                RecentFile {
                    name,
                    path,
                    size: meta.len(),
                },
            ));
        }
    }
    entries.sort_by(|a, b| b.0.cmp(&a.0));
    entries.into_iter().take(3).map(|(_, file)| file).collect()
}

fn recent_matches(a: &[RecentFile], b: &[RecentFile]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(left, right)| left.name == right.name && left.size == right.size)
}

fn format_size(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    }
}

fn format_output_summary(
    width: u32,
    height: u32,
    fps: u32,
    bitrate_mbps: u32,
    codec: Codec,
) -> (String, u32) {
    let pixels_per_sec = (width as f64) * (height as f64) * (fps.max(1) as f64);
    if pixels_per_sec <= 0.0 {
        return (format!("{} × {}", width, height), MUTED);
    }
    let bppf = (bitrate_mbps as f64 * 1_000_000.0) / pixels_per_sec;
    let starved = if codec == Codec::Hevc {
        bppf < 0.06
    } else {
        bppf < 0.10
    };
    let color = if starved { AMBER } else { MUTED };
    (format!("{} × {}  ·  {:.2} bppf", width, height, bppf), color)
}

#[repr(C)]
struct WinSystemTime {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

#[repr(C)]
struct WinPoint {
    x: i32,
    y: i32,
}

#[repr(C)]
struct WinMsg {
    hwnd: *mut c_void,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    point: WinPoint,
}

unsafe extern "system" {
    fn GetLocalTime(system_time: *mut WinSystemTime);
    fn RegisterHotKey(hwnd: *mut c_void, id: i32, modifiers: u32, vk: u32) -> i32;
    fn GetMessageW(msg: *mut WinMsg, hwnd: *mut c_void, min: u32, max: u32) -> i32;
}

const MOD_NOREPEAT: u32 = 0x4000;
const VK_F9: u32 = 0x78;
const VK_F10: u32 = 0x79;
const WM_HOTKEY: u32 = 0x0312;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hotkey {
    Toggle,
    Pause,
}

struct Hotkeys {
    receiver: Receiver<Hotkey>,
    toggle: bool,
    pause: bool,
}

fn listen_for_hotkeys() -> Hotkeys {
    let (sender, receiver) = mpsc::channel();
    let (ready_sender, ready_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let toggle = unsafe { RegisterHotKey(std::ptr::null_mut(), 1, MOD_NOREPEAT, VK_F9) != 0 };
        let pause = unsafe { RegisterHotKey(std::ptr::null_mut(), 2, MOD_NOREPEAT, VK_F10) != 0 };
        let _ = ready_sender.send((toggle, pause));
        if !toggle && !pause {
            return;
        }
        loop {
            let mut message = WinMsg {
                hwnd: std::ptr::null_mut(),
                message: 0,
                wparam: 0,
                lparam: 0,
                time: 0,
                point: WinPoint { x: 0, y: 0 },
            };
            let result = unsafe { GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) };
            if result <= 0 {
                break;
            }
            if message.message == WM_HOTKEY {
                let event = match message.wparam {
                    1 => Some(Hotkey::Toggle),
                    2 => Some(Hotkey::Pause),
                    _ => None,
                };
                if let Some(event) = event {
                    let _ = sender.send(event);
                }
            }
        }
    });
    let (toggle, pause) = ready_receiver.recv().unwrap_or((false, false));
    Hotkeys {
        receiver,
        toggle,
        pause,
    }
}

fn local_timestamp() -> String {
    let mut time = WinSystemTime {
        year: 0,
        month: 0,
        day_of_week: 0,
        day: 0,
        hour: 0,
        minute: 0,
        second: 0,
        milliseconds: 0,
    };
    unsafe { GetLocalTime(&mut time) };
    format!(
        "{:04}-{:02}-{:02} {:02}-{:02}-{:02}",
        time.year, time.month, time.day, time.hour, time.minute, time.second
    )
}

fn format_duration(duration: Duration) -> String {
    let total = duration.as_secs();
    format!("{:02}:{:02}:{:02}", total / 3600, (total / 60) % 60, total % 60)
}

fn output_directory() -> PathBuf {
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        let path = PathBuf::from(profile).join("Videos").join("Recorder");
        if std::fs::create_dir_all(&path).is_ok() {
            return path;
        }
    }
    let fallback = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("recordings")))
        .unwrap_or_else(|| PathBuf::from("recordings"));
    let _ = std::fs::create_dir_all(&fallback);
    fallback
}

fn caps(text: impl Into<SharedString>) -> impl IntoElement {
    let text: SharedString = text.into();
    div()
        .font_family("Consolas")
        .text_size(px(10.))
        .text_color(rgb(MUTED))
        .child(text)
}

fn hairline() -> impl IntoElement {
    div().h(px(1.)).w_full().bg(rgb(HAIRLINE))
}

fn tab_option<F>(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    selected: bool,
    enabled: bool,
    on_click: F,
) -> impl IntoElement
where
    F: Fn(&ClickEvent, &mut Window, &mut App) + 'static,
{
    let label: SharedString = label.into();
    let mut option = div()
        .id(id)
        .pb(px(7.))
        .border_b_2()
        .font_family("Bahnschrift")
        .text_size(px(14.))
        .font_weight(FontWeight::MEDIUM)
        .child(label);

    if selected {
        option = option.text_color(rgb(INK)).border_color(rgb(INK));
        if enabled {
            option = option.cursor_pointer();
        }
    } else if enabled {
        option = option
            .text_color(rgb(MUTED))
            .border_color(rgb(PAPER))
            .cursor_pointer()
            .hover(|style| style.text_color(rgb(INK)).border_color(rgb(FAINT)))
            .on_click(on_click);
    } else {
        option = option
            .text_color(rgb(FAINT))
            .border_color(rgb(PAPER))
            .opacity(0.7);
    }

    option
}

fn window_button<F>(
    id: &'static str,
    glyph: &'static str,
    dangerous: bool,
    on_click: F,
) -> impl IntoElement
where
    F: Fn(&ClickEvent, &mut Window, &mut App) + 'static,
{
    div()
        .id(id)
        .w(px(44.))
        .h(px(44.))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(12.))
        .text_color(rgb(INK_SOFT))
        .cursor_pointer()
        .child(glyph)
        .hover(move |style| {
            if dangerous {
                style.bg(rgb(ACCENT)).text_color(rgb(PAPER_HI))
            } else {
                style.bg(rgb(PAPER_DIM)).text_color(rgb(INK))
            }
        })
        .on_click(on_click)
}

fn titlebar(cx: &mut Context<RecorderApp>) -> impl IntoElement {
    div()
        .id("titlebar")
        .h(px(44.))
        .flex_none()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .id("titlebar-drag")
                .flex_1()
                .h_full()
                .flex()
                .items_center()
                .gap(px(9.))
                .pl(px(26.))
                .on_mouse_down(MouseButton::Left, |_, window, _| window.start_window_move())
                .child(div().size(px(8.)).rounded_full().bg(rgb(ACCENT)))
                .child(
                    div()
                        .font_family("Bahnschrift")
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(INK))
                        .child("RECORDER"),
                )
                .child(
                    div()
                        .font_family("Consolas")
                        .text_size(px(10.))
                        .text_color(rgb(MUTED))
                        .child("v0.4"),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .h_full()
                .child(window_button(
                    "win-min",
                    "\u{2013}",
                    false,
                    cx.listener(|_, _, window, _| window.minimize_window()),
                ))
                .child(window_button(
                    "win-close",
                    "\u{2715}",
                    true,
                    cx.listener(|this, _, window, _| {
                        this.finish_before_close();
                        window.remove_window();
                    }),
                )),
        )
}

struct RecorderApp {
    shared: Arc<Mutex<Shared>>,
    control: Option<Control>,
    startup: Option<Receiver<Result<Control, String>>>,
    monitors: Vec<Monitor>,
    displays: Vec<DisplayInfo>,
    selected: usize,
    resolution: ResolutionPreset,
    fps: u32,
    bitrate: u32,
    codec: Codec,
    show_cursor: bool,
    system_audio: bool,
    microphone: bool,
    audio_note: Option<String>,
    output_dir: PathBuf,
    countdown_started: Option<Instant>,
    hotkey: Option<Receiver<Hotkey>>,
    hotkey_f9: bool,
    hotkey_f10: bool,
    pending_stop: bool,
    recent: Vec<RecentFile>,
    recent_refreshed_for: Option<PathBuf>,
}

impl RecorderApp {
    fn new(cx: &mut Context<Self>) -> Self {
        let mut monitors = Vec::new();
        let mut displays = Vec::new();
        if let Ok(list) = Monitor::enumerate() {
            for monitor in list {
                displays.push(DisplayInfo {
                    width: monitor.width().unwrap_or(0),
                    height: monitor.height().unwrap_or(0),
                    refresh: monitor.refresh_rate().unwrap_or(0),
                });
                monitors.push(monitor);
            }
        }

        let output_dir = output_directory();
        let recent = list_recent(&output_dir);
        let hotkeys = listen_for_hotkeys();
        let saved = settings::load();

        let app = Self {
            shared: Arc::new(Mutex::new(Shared::new())),
            control: None,
            startup: None,
            monitors,
            displays,
            selected: 0,
            resolution: ResolutionPreset::from_label(&saved.resolution),
            fps: saved.fps,
            bitrate: saved.bitrate,
            codec: if saved.codec == "HEVC" {
                Codec::Hevc
            } else {
                Codec::H264
            },
            show_cursor: saved.show_cursor,
            system_audio: saved.system_audio,
            microphone: saved.microphone,
            audio_note: None,
            output_dir,
            countdown_started: None,
            hotkey: Some(hotkeys.receiver),
            hotkey_f9: hotkeys.toggle,
            hotkey_f10: hotkeys.pause,
            pending_stop: false,
            recent,
            recent_refreshed_for: None,
        };

        cx.spawn(async move |this, cx| {
            let mut signature = (Phase::Idle, 0u64, 0u8, usize::MAX, false);
            let mut interval = Duration::from_millis(100);
            loop {
                cx.background_executor().timer(interval).await;
                let result = this.update(cx, |app, cx| {
                    let mut changed = app.tick(cx);
                    let current = app.signature();
                    if current != signature {
                        signature = current;
                        changed = true;
                    }
                    if changed {
                        cx.notify();
                    }
                    app.tick_interval()
                });
                match result {
                    Ok(next) => interval = next,
                    Err(_) => break,
                }
            }
        })
        .detach();

        app
    }

    fn persist(&self) {
        settings::Settings {
            resolution: self.resolution.label().to_string(),
            fps: self.fps,
            bitrate: self.bitrate,
            codec: if self.codec == Codec::Hevc { "HEVC" } else { "H264" }.to_string(),
            show_cursor: self.show_cursor,
            system_audio: self.system_audio,
            microphone: self.microphone,
        }
        .save();
    }

    fn countdown_remaining(&self) -> Option<u8> {
        self.countdown_started.map(|started| {
            let remaining = COUNTDOWN.saturating_sub(started.elapsed());
            let seconds = (remaining.as_millis() as u64).div_ceil(1000);
            seconds.max(1).min(u8::MAX as u64) as u8
        })
    }

    fn tick_interval(&self) -> Duration {
        let active = self.countdown_started.is_some()
            || self.startup.is_some()
            || matches!(
                self.shared.lock().unwrap().phase,
                Phase::Starting | Phase::Recording | Phase::Stopping
            );
        if active {
            Duration::from_millis(10)
        } else {
            Duration::from_millis(100)
        }
    }

    fn signature(&self) -> (Phase, u64, u8, usize, bool) {
        let shared = self.shared.lock().unwrap();
        (
            shared.phase.clone(),
            shared.elapsed().as_secs(),
            self.countdown_remaining().unwrap_or(0),
            self.recent.len(),
            shared.paused,
        )
    }

    fn tick(&mut self, cx: &mut Context<Self>) -> bool {
        let mut changed = false;

        let events: Vec<Hotkey> = self
            .hotkey
            .as_ref()
            .map(|receiver| receiver.try_iter().collect())
            .unwrap_or_default();
        for event in events {
            match event {
                Hotkey::Toggle => self.primary_action(cx),
                Hotkey::Pause => self.toggle_pause(cx),
            }
            changed = true;
        }

        if let Some(started) = self.countdown_started {
            if started.elapsed() >= COUNTDOWN {
                self.countdown_started = None;
                self.start_recording(cx);
                changed = true;
            }
        }

        if let Some(receiver) = &self.startup {
            let outcome = match receiver.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some(Err("Capture startup stopped unexpectedly.".to_string()))
                }
            };
            if let Some(result) = outcome {
                self.startup = None;
                match result {
                    Ok(control) => {
                        if self.pending_stop {
                            self.pending_stop = false;
                            control
                                .halt_handle()
                                .store(true, std::sync::atomic::Ordering::SeqCst);
                            self.shared.lock().unwrap().phase = Phase::Stopping;
                            recorder::stop_capture(control, self.shared.clone());
                        } else {
                            self.control = Some(control);
                        }
                    }
                    Err(err) => {
                        self.pending_stop = false;
                        let mut shared = self.shared.lock().unwrap();
                        shared.phase = Phase::Failed(err);
                        shared.started_at = None;
                        shared.finalize_done = true;
                    }
                }
                changed = true;
            }
        }

        if self.control.is_some() {
            let stale = matches!(
                self.shared.lock().unwrap().phase,
                Phase::Idle | Phase::Saved(_) | Phase::Failed(_)
            );
            if stale && let Some(control) = self.control.take() {
                std::thread::spawn(move || {
                    let _ = control.stop();
                });
                changed = true;
            }
        }

        let saved_path = match &self.shared.lock().unwrap().phase {
            Phase::Saved(path) => Some(path.clone()),
            _ => None,
        };
        match saved_path {
            Some(path) => {
                if self.recent_refreshed_for.as_ref() != Some(&path) {
                    let fresh = list_recent(&self.output_dir);
                    if !recent_matches(&fresh, &self.recent) {
                        self.recent = fresh;
                        changed = true;
                    }
                    let found = path
                        .file_name()
                        .map(|name| {
                            self.recent
                                .iter()
                                .any(|file| file.name == name.to_string_lossy())
                        })
                        .unwrap_or(true);
                    if found {
                        self.recent_refreshed_for = Some(path);
                    }
                }
            }
            None => {
                self.recent_refreshed_for = None;
            }
        }

        changed
    }

    fn primary_action(&mut self, cx: &mut Context<Self>) {
        if self.countdown_started.is_some() {
            self.countdown_started = None;
            cx.notify();
            return;
        }

        let phase = self.shared.lock().unwrap().phase.clone();
        match phase {
            Phase::Recording => self.stop_recording(cx),
            Phase::Idle | Phase::Saved(_) | Phase::Failed(_) => {
                if !self.displays.is_empty() {
                    self.countdown_started = Some(Instant::now());
                    cx.notify();
                }
            }
            _ => {}
        }
    }

    fn toggle_pause(&mut self, cx: &mut Context<Self>) {
        {
            let mut shared = self.shared.lock().unwrap();
            if !matches!(shared.phase, Phase::Recording) {
                return;
            }
            if shared.is_paused() {
                shared.resume();
            } else {
                shared.pause();
            }
        }
        cx.notify();
    }

    fn start_recording(&mut self, cx: &mut Context<Self>) {
        self.pending_stop = false;
        let editable = {
            let shared = self.shared.lock().unwrap();
            matches!(shared.phase, Phase::Idle | Phase::Saved(_) | Phase::Failed(_))
        };
        if !editable {
            return;
        }

        if let Some(stale) = self.control.take() {
            std::thread::spawn(move || {
                let _ = stale.stop();
            });
        }

        let Some(display) = self.displays.get(self.selected).copied() else {
            self.shared.lock().unwrap().phase =
                Phase::Failed("No display is available to capture.".into());
            cx.notify();
            return;
        };
        let Some(monitor) = self.monitors.get(self.selected).copied() else {
            self.shared.lock().unwrap().phase =
                Phase::Failed("No display is available to capture.".into());
            cx.notify();
            return;
        };

        let _ = std::fs::create_dir_all(&self.output_dir);
        let output = self
            .output_dir
            .join(format!("Recording {}.mp4", local_timestamp()));
        let (target_width, target_height) = self.resolution.target(display);

        {
            let mut shared = self.shared.lock().unwrap();
            shared.phase = Phase::Starting;
            shared.started_at = None;
            shared.last_elapsed = Duration::ZERO;
            shared.output = Some(output.clone());
            shared.cancel_requested = false;
            shared.finalize_done = false;
        }

        let mut notes: Vec<String> = Vec::new();
        let audio_capture = if self.system_audio {
            match SystemAudio::start() {
                Ok(capture) => Some(capture),
                Err(_) => {
                    notes.push("system audio unavailable".to_string());
                    None
                }
            }
        } else {
            None
        };
        let mic_capture = if self.microphone {
            match Microphone::start() {
                Ok(capture) => Some(capture),
                Err(_) => {
                    notes.push("microphone unavailable".to_string());
                    None
                }
            }
        } else {
            None
        };
        self.audio_note = if notes.is_empty() {
            None
        } else {
            Some(notes.join(", "))
        };

        let flags = recorder::CaptureFlags {
            width: target_width,
            height: target_height,
            fps: self.fps,
            bitrate: self.bitrate * 1_000_000,
            codec: self.codec,
            show_cursor: self.show_cursor,
            output,
            audio: audio_capture,
            mic: mic_capture,
            shared: self.shared.clone(),
        };

        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(recorder::start_capture(monitor, flags));
        });
        self.startup = Some(receiver);
        cx.notify();
    }

    fn stop_recording(&mut self, cx: &mut Context<Self>) {
        if let Some(control) = self.control.take() {
            // Halt capture synchronously on the UI thread before the stop worker runs.
            control
                .halt_handle()
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.shared.lock().unwrap().phase = Phase::Stopping;
            recorder::stop_capture(control, self.shared.clone());
        } else if self.startup.is_some() {
            // Recording is visible but the startup channel has not delivered the Control yet.
            self.pending_stop = true;
            self.shared.lock().unwrap().phase = Phase::Stopping;
        }
        cx.notify();
    }

    fn finish_before_close(&mut self) {
        self.countdown_started = None;
        self.shared.lock().unwrap().cancel_requested = true;
        if let Some(receiver) = self.startup.take() {
            match receiver.recv_timeout(Duration::from_secs(15)) {
                Ok(Ok(control)) => {
                    control
                        .halt_handle()
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    self.pending_stop = false;
                    self.shared.lock().unwrap().phase = Phase::Stopping;
                    recorder::stop_capture_blocking(control, self.shared.clone());
                    return;
                }
                Ok(Err(err)) => {
                    self.pending_stop = false;
                    let mut shared = self.shared.lock().unwrap();
                    shared.phase = Phase::Failed(err);
                    shared.started_at = None;
                    shared.finalize_done = true;
                    return;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // Startup thread is still initializing; `cancel_requested` makes it clean up
                    // as soon as it can, and the bounded wait keeps close responsive.
                    self.pending_stop = false;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.pending_stop = false;
                    let mut shared = self.shared.lock().unwrap();
                    if !shared.finalize_done {
                        shared.phase = Phase::Failed("Capture startup stopped unexpectedly.".to_string());
                        shared.started_at = None;
                        shared.finalize_done = true;
                    }
                    return;
                }
            }
        }
        if let Some(control) = self.control.take() {
            control
                .halt_handle()
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.shared.lock().unwrap().phase = Phase::Stopping;
            recorder::stop_capture_blocking(control, self.shared.clone());
            return;
        }
        // A stop/finalize started from the Stop button or F9 may still be running on its
        // worker thread; wait for the finalize-done latch so the file is complete before exit.
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let shared = self.shared.lock().unwrap();
            if shared.finalize_done || matches!(shared.phase, Phase::Idle | Phase::Saved(_) | Phase::Failed(_)) {
                break;
            }
            drop(shared);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn source_row(&self, index: usize, editable: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let display = self.displays[index];
        let selected = index == self.selected;
        let meta = if display.refresh > 0 {
            format!("{} × {}  ·  {} Hz", display.width, display.height, display.refresh)
        } else {
            format!("{} × {}", display.width, display.height)
        };

        let mut row = div()
            .id(("display", index))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .py(px(10.))
            .border_b_1()
            .border_color(rgb(HAIRLINE))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(12.))
                    .child(
                        div()
                            .size(px(7.))
                            .rounded(px(1.))
                            .bg(rgb(if selected { ACCENT } else { HAIRLINE })),
                    )
                    .child(
                        div()
                            .font_family("Bahnschrift")
                            .text_size(px(15.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(if selected { INK } else { INK_SOFT }))
                            .child(format!("Display {}", index + 1)),
                    ),
            )
            .child(
                div()
                    .font_family("Consolas")
                    .text_size(px(11.))
                    .text_color(rgb(MUTED))
                    .child(meta),
            );

        if !selected && editable {
            row = row
                .cursor_pointer()
                .hover(|style| style.bg(rgb(PAPER_DIM)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.selected = index;
                    cx.notify();
                }));
        } else if !selected {
            row = row.opacity(0.5);
        }

        row
    }

    fn cursor_switch(&self, editable: bool, cx: &mut Context<Self>) -> AnyElement {
        let mut switch = div()
            .id("cursor-toggle")
            .w(px(34.))
            .h(px(20.))
            .p(px(2.))
            .rounded_full()
            .border_1()
            .flex()
            .items_center()
            .child(div().size(px(14.)).rounded_full().bg(rgb(PAPER_HI)));

        if self.show_cursor {
            switch = switch
                .bg(rgb(INK))
                .border_color(rgb(INK))
                .justify_end();
        } else {
            switch = switch
                .bg(rgb(PAPER))
                .border_color(rgb(FAINT))
                .justify_start();
        }

        if editable {
            switch = switch
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.show_cursor = !this.show_cursor;
                    this.persist();
                    cx.notify();
                }));
        } else {
            switch = switch.opacity(0.55);
        }

        switch.into_any_element()
    }

    fn audio_switch(&self, editable: bool, cx: &mut Context<Self>) -> AnyElement {
        let mut switch = div()
            .id("audio-toggle")
            .w(px(34.))
            .h(px(20.))
            .p(px(2.))
            .rounded_full()
            .border_1()
            .flex()
            .items_center()
            .child(div().size(px(14.)).rounded_full().bg(rgb(PAPER_HI)));

        if self.system_audio {
            switch = switch
                .bg(rgb(INK))
                .border_color(rgb(INK))
                .justify_end();
        } else {
            switch = switch
                .bg(rgb(PAPER))
                .border_color(rgb(FAINT))
                .justify_start();
        }

        if editable {
            switch = switch
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.system_audio = !this.system_audio;
                    this.audio_note = None;
                    this.persist();
                    cx.notify();
                }));
        } else {
            switch = switch.opacity(0.55);
        }

        switch.into_any_element()
    }

    fn microphone_switch(&self, editable: bool, cx: &mut Context<Self>) -> AnyElement {
        let mut switch = div()
            .id("mic-toggle")
            .w(px(34.))
            .h(px(20.))
            .p(px(2.))
            .rounded_full()
            .border_1()
            .flex()
            .items_center()
            .child(div().size(px(14.)).rounded_full().bg(rgb(PAPER_HI)));

        if self.microphone {
            switch = switch
                .bg(rgb(INK))
                .border_color(rgb(INK))
                .justify_end();
        } else {
            switch = switch
                .bg(rgb(PAPER))
                .border_color(rgb(FAINT))
                .justify_start();
        }

        if editable {
            switch = switch
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.microphone = !this.microphone;
                    this.audio_note = None;
                    this.persist();
                    cx.notify();
                }));
        } else {
            switch = switch.opacity(0.55);
        }

        switch.into_any_element()
    }
}

impl Render for RecorderApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (phase, elapsed, paused, last_dropped) = {
            let shared = self.shared.lock().unwrap();
            (
                shared.phase.clone(),
                shared.elapsed(),
                shared.paused,
                shared.last_dropped_frames,
            )
        };
        let counting = self.countdown_started.is_some();
        let countdown_remaining = self.countdown_remaining();
        let editable = !counting
            && matches!(phase, Phase::Idle | Phase::Saved(_) | Phase::Failed(_));
        let recording = phase == Phase::Recording;
        let busy = matches!(phase, Phase::Starting | Phase::Stopping);

        let timer = match countdown_remaining {
            Some(remaining) => format!("{:02}", remaining),
            None => format_duration(elapsed),
        };
        let timer_color = if counting || (recording && !paused) {
            ACCENT
        } else if recording {
            INK_SOFT
        } else {
            INK
        };

        let display = self.displays.get(self.selected).copied().unwrap_or(DisplayInfo {
            width: 0,
            height: 0,
            refresh: 0,
        });

        let (dot, status, status_color) = if counting {
            (AMBER, "Starting capture".to_string(), MUTED)
        } else {
            match &phase {
                Phase::Idle => (
                    FAINT,
                    match &self.audio_note {
                        Some(note) => format!("Ready — {}", note),
                        None => "Ready".to_string(),
                    },
                    MUTED,
                ),
                Phase::Starting => (AMBER, "Starting capture".to_string(), MUTED),
                Phase::Recording => {
                    let label = if paused { "Paused" } else { "Recording" };
                    let (output_w, output_h) = self.resolution.target(display);
                    (
                        if paused { AMBER } else { ACCENT },
                        format!(
                            "{} Display {}  —  {} × {}  ·  {} fps  ·  {} Mbps",
                            label,
                            self.selected + 1,
                            output_w,
                            output_h,
                            self.fps,
                            self.bitrate
                        ),
                        INK_SOFT,
                    )
                }
                Phase::Stopping => (AMBER, "Finishing file".to_string(), MUTED),
                Phase::Saved(path) => {
                    let name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "recording".into());
                    let text = if last_dropped > 0 {
                        format!("Saved  —  {}  ·  {} dropped", name, last_dropped)
                    } else {
                        format!("Saved  —  {}", name)
                    };
                    (GREEN, text, INK_SOFT)
                }
                Phase::Failed(message) => (ACCENT, message.clone(), ACCENT),
            }
        };

        let base_caption = if counting {
            "CANCEL"
        } else {
            match &phase {
                Phase::Recording => "STOP",
                Phase::Starting => "STARTING",
                Phase::Stopping => "FINISHING",
                _ => "RECORD",
            }
        };
        let caption = if self.hotkey_f9 && !busy {
            format!("{}  ·  F9", base_caption)
        } else {
            base_caption.to_string()
        };

        let inner: AnyElement = if recording {
            div()
                .size(px(18.))
                .rounded(px(2.))
                .bg(rgb(PAPER_HI))
                .into_any_element()
        } else {
            div()
                .size(px(20.))
                .rounded_full()
                .bg(rgb(PAPER_HI))
                .into_any_element()
        };

        let mut record_button = div()
            .id("record-action")
            .size(px(74.))
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            .child(inner);

        if counting {
            record_button = record_button
                .bg(rgb(ACCENT))
                .cursor_pointer()
                .hover(|style| style.bg(rgb(ACCENT_DEEP)))
                .on_click(cx.listener(|this, _, _, cx| this.primary_action(cx)));
        } else if busy || (!recording && self.displays.is_empty()) {
            record_button = record_button.bg(rgb(0xC9C3B7));
        } else if recording {
            record_button = record_button
                .bg(rgb(INK))
                .cursor_pointer()
                .hover(|style| style.bg(rgb(0x2B2F36)))
                .on_click(cx.listener(|this, _, _, cx| this.primary_action(cx)));
        } else {
            record_button = record_button
                .bg(rgb(ACCENT))
                .cursor_pointer()
                .hover(|style| style.bg(rgb(ACCENT_DEEP)))
                .on_click(cx.listener(|this, _, _, cx| this.primary_action(cx)));
        }

        let pause_icon: AnyElement = if paused {
            div()
                .font_family("Segoe UI Symbol")
                .text_size(px(13.))
                .text_color(rgb(INK))
                .child("\u{25B6}")
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_row()
                .gap(px(4.))
                .child(div().w(px(4.)).h(px(13.)).rounded(px(1.)).bg(rgb(INK)))
                .child(div().w(px(4.)).h(px(13.)).rounded(px(1.)).bg(rgb(INK)))
                .into_any_element()
        };

        let pause_button = div()
            .id("pause-action")
            .size(px(46.))
            .rounded_full()
            .border_1()
            .border_color(rgb(INK))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(|style| style.bg(rgb(PAPER_DIM)))
            .on_click(cx.listener(|this, _, _, cx| this.toggle_pause(cx)))
            .child(pause_icon);

        let pause_caption = if self.hotkey_f10 {
            if paused { "RESUME  ·  F10" } else { "PAUSE  ·  F10" }
        } else if paused {
            "RESUME"
        } else {
            "PAUSE"
        };

        let hero = div()
            .flex()
            .flex_row()
            .items_end()
            .justify_between()
            .w_full()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(caps("ELAPSED"))
                    .child(
                        div()
                            .font_family("Bahnschrift")
                            .font_weight(FontWeight::LIGHT)
                            .text_size(px(88.))
                            .line_height(px(84.))
                            .text_color(rgb(timer_color))
                            .child(timer),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(div().size(px(6.)).rounded_full().bg(rgb(dot)))
                            .child(
                                div()
                                    .max_w(px(430.))
                                    .font_family("Bahnschrift")
                                    .text_size(px(12.5))
                                    .text_color(rgb(status_color))
                                    .child(status),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_end()
                    .gap(px(18.))
                    .pb(px(1.))
                    .when(recording && !counting, |row| {
                        row.child(
                            div()
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap(px(10.))
                                .child(pause_button)
                                .child(caps(pause_caption)),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(10.))
                            .child(record_button)
                            .child(caps(caption)),
                    ),
            );

        let mut source_rows = div().flex().flex_col().flex_1();
        if self.displays.is_empty() {
            source_rows = source_rows.child(
                div()
                    .py(px(10.))
                    .font_family("Bahnschrift")
                    .text_size(px(13.))
                    .text_color(rgb(ACCENT))
                    .child("No displays detected"),
            );
        } else {
            for index in 0..self.displays.len() {
                source_rows = source_rows.child(self.source_row(index, editable, cx));
            }
        }

        let mut resolution_tabs = div().flex().flex_row().gap(px(20.));
        for preset in ResolutionPreset::ALL {
            resolution_tabs = resolution_tabs.child(tab_option(
                ("resolution", preset as usize),
                preset.label(),
                self.resolution == preset,
                editable,
                cx.listener(move |this, _, _, cx| {
                    this.resolution = preset;
                    this.persist();
                    cx.notify();
                }),
            ));
        }

        let mut fps_tabs = div().flex().flex_row().gap(px(20.));
        for value in [30u32, 60, 120, 144] {
            fps_tabs = fps_tabs.child(tab_option(
                ("fps", value as usize),
                format!("{}", value),
                self.fps == value,
                editable,
                cx.listener(move |this, _, _, cx| {
                    this.fps = value;
                    this.persist();
                    cx.notify();
                }),
            ));
        }

        let mut bitrate_tabs = div().flex().flex_row().gap(px(20.));
        for value in [10u32, 25, 50, 100] {
            bitrate_tabs = bitrate_tabs.child(tab_option(
                ("bitrate", value as usize),
                format!("{}", value),
                self.bitrate == value,
                editable,
                cx.listener(move |this, _, _, cx| {
                    this.bitrate = value;
                    this.persist();
                    cx.notify();
                }),
            ));
        }

        let codec_tabs = div()
            .flex()
            .flex_row()
            .gap(px(20.))
            .child(tab_option(
                ("codec", 0usize),
                Codec::H264.label(),
                self.codec == Codec::H264,
                editable,
                cx.listener(|this, _, _, cx| {
                    this.codec = Codec::H264;
                    this.persist();
                    cx.notify();
                }),
            ))
            .child(tab_option(
                ("codec", 1usize),
                Codec::Hevc.label(),
                self.codec == Codec::Hevc,
                editable,
                cx.listener(|this, _, _, cx| {
                    this.codec = Codec::Hevc;
                    this.persist();
                    cx.notify();
                }),
            ));

        let pointer_control = div()
            .h(px(27.))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.))
            .child(self.cursor_switch(editable, cx))
            .child(
                div()
                    .font_family("Bahnschrift")
                    .text_size(px(13.))
                    .text_color(rgb(if self.show_cursor { INK_SOFT } else { MUTED }))
                    .child("Show pointer"),
            );

        let audio_control = div()
            .h(px(27.))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.))
            .child(self.audio_switch(editable, cx))
            .child(
                div()
                    .font_family("Bahnschrift")
                    .text_size(px(13.))
                    .text_color(rgb(if self.system_audio { INK_SOFT } else { MUTED }))
                    .child("System audio"),
            );

        let mic_control = div()
            .h(px(27.))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.))
            .child(self.microphone_switch(editable, cx))
            .child(
                div()
                    .font_family("Bahnschrift")
                    .text_size(px(13.))
                    .text_color(rgb(if self.microphone { INK_SOFT } else { MUTED }))
                    .child("Microphone"),
            );

        let (output_size_text, output_size_color) = if self.displays.is_empty() {
            ("—".to_string(), MUTED)
        } else {
            let (width, height) = self.resolution.target(display);
            format_output_summary(width, height, self.fps, self.bitrate, self.codec)
        };

        let settings = div()
            .flex()
            .flex_row()
            .gap(px(24.))
            .child(
                div()
                    .w(px(86.))
                    .flex_none()
                    .pt(px(1.))
                    .child(caps("CAPTURE")),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .flex_1()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(caps("RESOLUTION"))
                                    .child(
                                        div()
                                            .font_family("Consolas")
                                            .text_size(px(10.))
                                            .text_color(rgb(output_size_color))
                                            .child(output_size_text),
                                    ),
                            )
                            .child(resolution_tabs),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(32.))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(8.))
                                    .flex_1()
                                    .child(caps("FRAME RATE · FPS"))
                                    .child(fps_tabs),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(8.))
                                    .flex_1()
                                    .child(caps("BITRATE · MBPS"))
                                    .child(bitrate_tabs),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(8.))
                                    .flex_1()
                                    .child(caps("CURSOR"))
                                    .child(pointer_control),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(32.))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(8.))
                                    .flex_1()
                                    .child(caps("CODEC"))
                                    .child(codec_tabs),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(8.))
                                    .flex_1()
                                    .child(caps("SYSTEM AUDIO"))
                                    .child(audio_control),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(8.))
                                    .flex_1()
                                    .child(caps("MICROPHONE"))
                                    .child(mic_control),
                            ),
                    ),
            );

        let mut recent_rows = div().flex().flex_col().flex_1().h(px(80.));
        if self.recent.is_empty() {
            recent_rows = recent_rows.child(
                div()
                    .py(px(4.))
                    .font_family("Bahnschrift")
                    .text_size(px(12.5))
                    .text_color(rgb(MUTED))
                    .child("No recordings yet"),
            );
        } else {
            for (index, file) in self.recent.iter().enumerate() {
                let path = file.path.clone();
                recent_rows = recent_rows.child(
                    div()
                        .id(("recent", index))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(12.))
                        .py(px(5.))
                        .cursor_pointer()
                        .hover(|style| style.text_color(rgb(ACCENT)))
                        .on_click(cx.listener(move |_, _, _, _| {
                            let _ = std::process::Command::new("explorer.exe")
                                .raw_arg(format!("/select,\"{}\"", path.display()))
                                .spawn();
                        }))
                        .child(
                            div()
                                .truncate()
                                .font_family("Consolas")
                                .text_size(px(11.))
                                .text_color(rgb(INK_SOFT))
                                .hover(|style| style.text_color(rgb(ACCENT)))
                                .child(file.name.clone()),
                        )
                        .child(
                            div()
                                .flex_none()
                                .font_family("Consolas")
                                .text_size(px(10.))
                                .text_color(rgb(MUTED))
                                .child(format_size(file.size)),
                        ),
                );
            }
        }

        let recent_band = div()
            .flex()
            .flex_row()
            .gap(px(24.))
            .child(
                div()
                    .w(px(86.))
                    .flex_none()
                    .pt(px(5.))
                    .child(caps("RECENT")),
            )
            .child(recent_rows);

        let open_link = div()
            .id("open-folder")
            .flex_none()
            .py(px(4.))
            .font_family("Bahnschrift")
            .text_size(px(12.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(rgb(INK))
            .cursor_pointer()
            .hover(|style| style.text_color(rgb(ACCENT)))
            .on_click(cx.listener(|this, _, _, _| {
                let _ = std::process::Command::new("explorer.exe")
                    .arg(&this.output_dir)
                    .spawn();
            }))
            .child("Open folder  \u{2197}");

        let footer = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(16.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(12.))
                    .flex_1()
                    .min_w(px(0.))
                    .child(caps("SAVES TO"))
                    .child(
                        div()
                            .truncate()
                            .font_family("Consolas")
                            .text_size(px(10.5))
                            .text_color(rgb(INK_SOFT))
                            .child(self.output_dir.display().to_string()),
                    ),
            )
            .child(open_link);

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(PAPER))
            .border_1()
            .border_color(rgb(0xC7C1B5))
            .font_family("Bahnschrift")
            .text_color(rgb(INK))
            .text_size(px(13.))
            .overflow_hidden()
            .child(titlebar(cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .px(px(26.))
                    .pt(px(10.))
                    .pb(px(18.))
                    .child(hero)
                    .child(div().h(px(18.)).flex_none())
                    .child(hairline())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(24.))
                            .child(
                                div()
                                    .w(px(86.))
                                    .flex_none()
                                    .pt(px(11.))
                                    .child(caps("SOURCE")),
                            )
                            .child(source_rows),
                    )
                    .child(div().h(px(6.)).flex_none())
                    .child(hairline())
                    .child(div().h(px(14.)).flex_none())
                    .child(settings)
                    .child(div().h(px(14.)).flex_none())
                    .child(hairline())
                    .child(div().h(px(10.)).flex_none())
                    .child(recent_band)
                    .child(div().h(px(10.)).flex_none())
                    .child(hairline())
                    .child(div().h(px(11.)).flex_none())
                    .child(footer),
            )
    }
}

fn main() {
    application()
        .with_quit_mode(gpui::QuitMode::LastWindowClosed)
        .run(|cx: &mut App| {
            let displays = Monitor::enumerate().map(|list| list.len()).unwrap_or(1);
            let extra = (displays.saturating_sub(1)) as f32;
            let height = BASE_H + ROW_H * extra;
            let bounds = Bounds::centered(None, size(px(WINDOW_W), px(height)), cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(gpui::TitlebarOptions {
                        title: Some("Recorder".into()),
                        appears_transparent: true,
                        traffic_light_position: None,
                    }),
                    is_resizable: false,
                    ..Default::default()
                },
                |window, cx| {
                    let view = cx.new(RecorderApp::new);
                    let weak = view.downgrade();
                    window.on_window_should_close(cx, move |_, cx| {
                        let _ = weak.update(cx, |app, _| app.finish_before_close());
                        true
                    });
                    view
                },
            )
            .detach_and_log_err(cx);
            cx.activate(true);
        });
}
