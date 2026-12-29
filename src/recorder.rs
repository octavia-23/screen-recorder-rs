use std::error::Error;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::audio::SystemAudio;
use crate::mic::{Microphone, mix_pcm, resample_to_stereo};
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use windows_capture::capture::{CaptureControl, Context as CaptureContext, GraphicsCaptureApiHandler};
use windows_capture::encoder::{
    AudioSender, AudioSettingsBuilder, ContainerSettingsBuilder, EncoderCounters, RecycledBuffer,
    VideoEncoder, VideoSettingsBuilder, VideoSettingsSubType,
};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::surface_pool::{ReusableStaging, SurfacePool};

pub type HandlerError = Box<dyn Error + Send + Sync>;
pub type Control = CaptureControl<CaptureHandler, HandlerError>;

const NATIVE_POOL_SLOTS: usize = 8;
const MAX_RETAINED_BUFFERS: usize = 2;
const AUDIO_PUMP_INTERVAL: Duration = Duration::from_millis(8);
const AUDIO_SILENCE_AFTER: Duration = Duration::from_millis(25);
const AUDIO_BLOCK_ALIGN: usize = 4;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn QueryPerformanceCounter(counter: *mut i64) -> i32;
    fn QueryPerformanceFrequency(frequency: *mut i64) -> i32;
}

fn qpc_to_100ns(ticks: i64) -> i64 {
    use std::sync::OnceLock;
    static FREQUENCY: OnceLock<i64> = OnceLock::new();
    let frequency = *FREQUENCY.get_or_init(|| {
        let mut frequency = 10_000_000i64;
        unsafe { QueryPerformanceFrequency(&mut frequency) };
        if frequency <= 0 { 10_000_000 } else { frequency }
    });
    if frequency == 10_000_000 {
        ticks
    } else {
        ((ticks as i128) * 10_000_000 / (frequency as i128)) as i64
    }
}

fn qpc_now_100ns() -> i64 {
    let mut counter = 0i64;
    unsafe { QueryPerformanceCounter(&mut counter) };
    qpc_to_100ns(counter)
}

fn lock_shared(shared: &Arc<Mutex<Shared>>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
}

impl Codec {
    pub fn label(self) -> &'static str {
        match self {
            Codec::H264 => "H.264",
            Codec::Hevc => "HEVC",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Starting,
    Recording,
    Stopping,
    Saved(PathBuf),
    Failed(String),
}

pub struct Shared {
    pub phase: Phase,
    pub started_at: Option<Instant>,
    pub last_elapsed: Duration,
    pub output: Option<PathBuf>,
    pub paused: bool,
    paused_at: Option<Instant>,
    paused_total: Duration,
    pause_intervals: Vec<(i64, i64)>,
    paused_at_ticks: Option<i64>,
}

impl Shared {
    pub fn new() -> Self {
        Self {
            phase: Phase::Idle,
            started_at: None,
            last_elapsed: Duration::ZERO,
            output: None,
            paused: false,
            paused_at: None,
            paused_total: Duration::ZERO,
            pause_intervals: Vec::new(),
            paused_at_ticks: None,
        }
    }

    pub fn elapsed(&self) -> Duration {
        match self.started_at {
            Some(started) => {
                let now = if self.paused {
                    self.paused_at.unwrap_or(started)
                } else {
                    Instant::now()
                };
                now.saturating_duration_since(started)
                    .saturating_sub(self.paused_total)
            }
            None => self.last_elapsed,
        }
    }

    pub fn pause(&mut self) {
        if !matches!(self.phase, Phase::Recording) || self.paused {
            return;
        }
        self.paused = true;
        self.paused_at = Some(Instant::now());
        self.paused_at_ticks = Some(qpc_now_100ns());
    }

    pub fn resume(&mut self) {
        if !matches!(self.phase, Phase::Recording) || !self.paused {
            return;
        }
        if let Some(at) = self.paused_at.take() {
            self.paused_total += at.elapsed();
        }
        if let Some(start) = self.paused_at_ticks.take() {
            let end = qpc_now_100ns();
            if end > start {
                self.pause_intervals.push((start, end));
            }
        }
        self.paused = false;
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Returns `(captured_during_pause, paused_ticks_before_capture)` for a frame whose QPC
    /// timestamp (100 ns units) is `raw_ts`. Uses the pause ledger recorded by `pause`/`resume`
    /// instead of frame-processing instants so shifted video timestamps stay continuous.
    fn pause_state_at(&self, raw_ts: i64) -> (bool, i64) {
        let mut overlap = 0i64;
        let mut in_pause = false;
        for &(start, end) in &self.pause_intervals {
            if raw_ts > start {
                overlap += raw_ts.min(end) - start;
            }
            if raw_ts >= start && raw_ts < end {
                in_pause = true;
            }
        }
        if let Some(start) = self.paused_at_ticks {
            if raw_ts > start {
                overlap += raw_ts - start;
            }
            if raw_ts >= start {
                in_pause = true;
            }
        }
        (in_pause, overlap)
    }

    fn reset_pause_ledger(&mut self) {
        self.paused = false;
        self.paused_at = None;
        self.paused_total = Duration::ZERO;
        self.pause_intervals.clear();
        self.paused_at_ticks = None;
    }
}

pub struct CaptureFlags {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
    pub codec: Codec,
    pub show_cursor: bool,
    pub output: PathBuf,
    pub audio: Option<SystemAudio>,
    pub mic: Option<Microphone>,
    pub shared: Arc<Mutex<Shared>>,
}

#[derive(Clone)]
struct BufferPool {
    free: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl BufferPool {
    fn new() -> Self {
        Self {
            free: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn acquire(&self, len: usize) -> Vec<u8> {
        let mut buffer = self
            .free
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop()
            .unwrap_or_default();
        if buffer.len() != len {
            buffer.resize(len, 0);
        }
        buffer
    }

    fn release(&self, buffer: Vec<u8>) {
        let mut free = self.free.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if free.len() < MAX_RETAINED_BUFFERS {
            free.push(buffer);
        }
    }
}

struct CpuScaler {
    resizer: Resizer,
    resize_options: ResizeOptions,
    staging: Option<ReusableStaging>,
}

impl CpuScaler {
    fn new() -> Self {
        Self {
            resizer: Resizer::new(),
            resize_options: ResizeOptions::new()
                .resize_alg(ResizeAlg::Convolution(FilterType::CatmullRom)),
            staging: None,
        }
    }

    fn send_scaled(
        &mut self,
        encoder: &mut VideoEncoder,
        frame: &Frame,
        timestamp: i64,
        target_width: u32,
        target_height: u32,
        buffers: &BufferPool,
        halt: &AtomicBool,
    ) -> Result<(), HandlerError> {
        let source_width = frame.width();
        let source_height = frame.height();
        if source_width == 0 || source_height == 0 {
            return Ok(());
        }
        if halt.load(Ordering::Relaxed) {
            return Ok(());
        }
        let format = frame.desc().Format;
        let needs_staging = self
            .staging
            .as_ref()
            .map(|staging| !staging.matches(source_width, source_height, format))
            .unwrap_or(true);
        if needs_staging {
            self.staging = Some(ReusableStaging::new_for_frame(
                frame,
                source_width,
                source_height,
                format,
            )?);
        }
        let staging = self.staging.as_mut().expect("staging created above");
        let target_len = target_width as usize * target_height as usize * 4;
        let target = buffers.acquire(target_len);
        let resizer = &mut self.resizer;
        let options = &self.resize_options;
        let outcome: Result<Vec<u8>, HandlerError> = staging.with_frame(frame, |packed| {
            let source = ImageRef::new(source_width, source_height, packed, PixelType::U8x4)?;
            let mut scaled = Image::from_vec_u8(target_width, target_height, target, PixelType::U8x4)?;
            resizer.resize(&source, &mut scaled, options)?;
            flip_rows(
                scaled.buffer_mut(),
                target_width as usize * 4,
                target_height as usize,
            );
            Ok(scaled.into_vec())
        })?;
        let bytes = outcome?;
        if halt.load(Ordering::Relaxed) {
            return Ok(());
        }
        let pool = buffers.clone();
        encoder.try_send_buffer_owned(
            RecycledBuffer::new(bytes, Some(Box::new(move |buffer| pool.release(buffer)))),
            timestamp,
        )?;
        Ok(())
    }
}

/// Scaled-output backend. The CPU CatmullRom path is the default; a GPU scaler
/// (VideoProcessorBlt into a `SurfacePool` lease, sent via `try_send_surface`) can be added as
/// another variant without touching the capture or stop logic.
enum Scaler {
    Cpu(CpuScaler),
}

impl Scaler {
    fn new() -> Self {
        Scaler::Cpu(CpuScaler::new())
    }

    #[allow(clippy::too_many_arguments)]
    fn send_scaled(
        &mut self,
        encoder: &mut VideoEncoder,
        frame: &Frame,
        timestamp: i64,
        target_width: u32,
        target_height: u32,
        buffers: &BufferPool,
        halt: &AtomicBool,
    ) -> Result<(), HandlerError> {
        match self {
            Scaler::Cpu(cpu) => {
                cpu.send_scaled(encoder, frame, timestamp, target_width, target_height, buffers, halt)
            }
        }
    }
}

struct AudioInputs {
    audio: Option<SystemAudio>,
    mic: Option<Microphone>,
    output_rate: u32,
    mic_rate: u32,
}

impl AudioInputs {
    fn enabled(&self) -> bool {
        self.audio.is_some() || self.mic.is_some()
    }

    fn pull(&self) -> Vec<u8> {
        let system = self
            .audio
            .as_ref()
            .map(|audio| audio.take_samples())
            .unwrap_or_default();
        let mic_raw = self
            .mic
            .as_ref()
            .map(|mic| mic.take_samples())
            .unwrap_or_default();
        match (self.audio.is_some(), self.mic.is_some()) {
            (true, false) => system,
            (false, true) => mic_raw,
            (true, true) => {
                if system.is_empty() && mic_raw.is_empty() {
                    return Vec::new();
                }
                let mic = if self.mic_rate != self.output_rate && self.mic_rate != 0 {
                    resample_to_stereo(&mic_raw, self.mic_rate, self.output_rate)
                } else {
                    mic_raw
                };
                mix_pcm(&system, &mic)
            }
            (false, false) => Vec::new(),
        }
    }

    fn discard(&self) {
        if let Some(audio) = &self.audio {
            let _ = audio.take_samples();
        }
        if let Some(mic) = &self.mic {
            let _ = mic.take_samples();
        }
    }
}

/// Timer-driven audio pump: pulls system/mic audio independently of video frame arrival,
/// inserts silence when the device produces nothing so the audio stream keeps advancing in
/// real time (a starved audio stream stalls MediaTranscoder), and discards audio while paused
/// without advancing the audio clock.
fn spawn_audio_pump(
    inputs: Arc<AudioInputs>,
    sender: AudioSender,
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
    started: Arc<AtomicBool>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        inputs.discard();
        let rate = inputs.output_rate.max(1) as usize;
        let mut last_emit = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(AUDIO_PUMP_INTERVAL);
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let paused = lock_shared(&shared).paused;
            if paused || !started.load(Ordering::Relaxed) {
                inputs.discard();
                last_emit = Instant::now();
                continue;
            }
            let data = inputs.pull();
            if !data.is_empty() {
                let aligned = data.len() - data.len() % AUDIO_BLOCK_ALIGN;
                if aligned > 0 {
                    let _ = sender.send_owned(data[..aligned].to_vec());
                }
                last_emit = Instant::now();
            } else {
                let idle = last_emit.elapsed();
                if idle >= AUDIO_SILENCE_AFTER {
                    let frames = (idle.as_nanos() * rate as u128 / 1_000_000_000) as usize;
                    let bytes = frames * AUDIO_BLOCK_ALIGN;
                    if bytes > 0 {
                        let _ = sender.send_owned(vec![0u8; bytes]);
                    }
                    last_emit = Instant::now();
                }
            }
        }
    })
}

struct StopTiming {
    stop_requested: Instant,
    capture_joined: Instant,
}

pub struct CaptureHandler {
    encoder: Option<VideoEncoder>,
    counters: Arc<EncoderCounters>,
    output: PathBuf,
    audio_inputs: Arc<AudioInputs>,
    audio_sender: AudioSender,
    audio_stop: Arc<AtomicBool>,
    audio_started: Arc<AtomicBool>,
    audio_pump: Option<JoinHandle<()>>,
    shared: Arc<Mutex<Shared>>,
    halt: Arc<AtomicBool>,
    target_width: u32,
    target_height: u32,
    scaler: Scaler,
    buffers: BufferPool,
    pool: Option<SurfacePool>,
    captured_frames: u64,
    pool_exhausted_drops: u64,
    video_epoch: Option<i64>,
    last_video_ts: i64,
    first_frame_ts: Option<i64>,
    last_frame_ts: Option<i64>,
    stats_written: bool,
}

impl CaptureHandler {
    fn stop_audio_pump(&mut self) {
        self.audio_stop.store(true, Ordering::Relaxed);
        if let Some(pump) = self.audio_pump.take() {
            let _ = pump.join();
        }
    }

    fn finish_encoder(&mut self, timing: Option<StopTiming>) {
        let Some(encoder) = self.encoder.take() else {
            return;
        };
        let finalize_started = Instant::now();
        self.stop_audio_pump();
        let (final_elapsed, paused) = {
            let shared = lock_shared(&self.shared);
            (shared.elapsed(), shared.paused)
        };
        if !paused && self.audio_inputs.enabled() {
            let pending = self.audio_inputs.pull();
            let aligned = pending.len() - pending.len() % AUDIO_BLOCK_ALIGN;
            if aligned > 0 {
                let _ = self.audio_sender.send_owned(pending[..aligned].to_vec());
            }
        }
        let result = encoder.finish();
        let finalize_ended = Instant::now();
        let encoded_frames = self.counters.encoded_frames.load(Ordering::Relaxed);
        let had_frames = encoded_frames > 0;
        let output = self.output.clone();
        if !had_frames || result.is_err() {
            let _ = std::fs::remove_file(&output);
        }
        {
            let mut shared = lock_shared(&self.shared);
            shared.last_elapsed = final_elapsed;
            shared.started_at = None;
            shared.reset_pause_ledger();
            if !matches!(shared.phase, Phase::Failed(_)) {
                shared.phase = if !had_frames {
                    Phase::Failed("Nothing was recorded".to_string())
                } else {
                    match result {
                        Ok(()) => Phase::Saved(output.clone()),
                        Err(err) => Phase::Failed(err.to_string()),
                    }
                };
            }
        }
        self.write_stats(timing, finalize_started, finalize_ended, &output);
    }

    fn write_stats(
        &mut self,
        timing: Option<StopTiming>,
        finalize_started: Instant,
        finalize_ended: Instant,
        output: &PathBuf,
    ) {
        if self.stats_written {
            return;
        }
        let Ok(path) = std::env::var("RECORDER_STATS_PATH") else {
            return;
        };
        if path.is_empty() {
            return;
        }
        self.stats_written = true;
        let millis = |from: Instant, to: Instant| -> f64 {
            to.saturating_duration_since(from).as_nanos() as f64 / 1_000_000.0
        };
        let stop_to_joined_ms = timing
            .as_ref()
            .map(|t| millis(t.stop_requested, t.capture_joined))
            .unwrap_or(0.0);
        let finalize_ms = match &timing {
            Some(t) => millis(t.stop_requested, finalize_ended),
            None => millis(finalize_started, finalize_ended),
        };
        let joined_to_finalize_start_ms = timing
            .as_ref()
            .map(|t| millis(t.capture_joined, finalize_started))
            .unwrap_or(0.0);
        let transcode_finalize_ms =
            self.counters.transcode_finalize_nanos.load(Ordering::Relaxed) as f64 / 1_000_000.0;
        let (pool_slots, pool_skips) = self
            .pool
            .as_ref()
            .map(|pool| (pool.allocated_slots(), pool.busy_skips()))
            .unwrap_or((0, 0));
        let json = format!(
            "{{\n  \"captured_frames\": {},\n  \"encoded_frames\": {},\n  \"dropped_frames\": {},\n  \"queue_max_depth\": {},\n  \"stop_request_to_capture_joined_ms\": {:.3},\n  \"finalize_ms\": {:.3},\n  \"first_frame_ts\": {},\n  \"last_frame_ts\": {},\n  \"output_path\": \"{}\",\n  \"pool_slots_allocated\": {},\n  \"pool_busy_skips\": {},\n  \"pool_exhausted_drops\": {},\n  \"audio_chunks_sent\": {},\n  \"audio_dropped_bytes\": {},\n  \"capture_joined_to_finalize_start_ms\": {:.3},\n  \"transcode_finalize_ms\": {:.3},\n  \"video_events\": {},\n  \"audio_events\": {},\n  \"video_in_flight_max\": {},\n  \"audio_in_flight_max\": {},\n  \"video_requests\": {}\n}}\n",
            self.captured_frames,
            self.counters.encoded_frames.load(Ordering::Relaxed),
            self.counters.dropped_frames.load(Ordering::Relaxed),
            self.counters.queue_max_depth.load(Ordering::Relaxed),
            stop_to_joined_ms,
            finalize_ms,
            self.first_frame_ts.unwrap_or(0),
            self.last_frame_ts.unwrap_or(0),
            escape_json(&output.to_string_lossy()),
            pool_slots,
            pool_skips,
            self.pool_exhausted_drops,
            self.counters.audio_chunks_sent.load(Ordering::Relaxed),
            self.counters.audio_dropped_bytes.load(Ordering::Relaxed),
            joined_to_finalize_start_ms,
            transcode_finalize_ms,
            self.counters.video_events.load(Ordering::Relaxed),
            self.counters.audio_events.load(Ordering::Relaxed),
            self.counters.video_in_flight_max.load(Ordering::Relaxed),
            self.counters.audio_in_flight_max.load(Ordering::Relaxed),
            self.counters.video_requests.load(Ordering::Relaxed),
        );
        let _ = std::fs::write(&path, json);
    }

    fn send_frame(
        &mut self,
        encoder: &mut VideoEncoder,
        frame: &mut Frame,
        timestamp: i64,
    ) -> Result<(), HandlerError> {
        let source_width = frame.width();
        let source_height = frame.height();
        if source_width == 0 || source_height == 0 {
            return Ok(());
        }
        if source_width == self.target_width && source_height == self.target_height {
            self.send_native_frame(encoder, frame, timestamp)
        } else {
            self.scaler.send_scaled(
                encoder,
                frame,
                timestamp,
                self.target_width,
                self.target_height,
                &self.buffers,
                &self.halt,
            )
        }
    }

    fn send_native_frame(
        &mut self,
        encoder: &mut VideoEncoder,
        frame: &mut Frame,
        timestamp: i64,
    ) -> Result<(), HandlerError> {
        let width = frame.width();
        let height = frame.height();
        if width == 0 || height == 0 {
            return Ok(());
        }
        let format = frame.desc().Format;
        let needs_pool = self
            .pool
            .as_ref()
            .map(|pool| !pool.matches(width, height, format))
            .unwrap_or(true);
        if needs_pool {
            self.pool = Some(SurfacePool::new_for_frame(frame, width, height, NATIVE_POOL_SLOTS));
        }
        let pool = self.pool.as_ref().expect("pool created above");
        let Some(lease) = pool.acquire() else {
            self.pool_exhausted_drops += 1;
            self.counters.dropped_frames.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        };
        pool.copy_frame_into(&lease, frame)?;
        encoder.try_send_surface(lease, timestamp)?;
        Ok(())
    }
}

impl Drop for CaptureHandler {
    fn drop(&mut self) {
        self.stop_audio_pump();
    }
}

fn escape_json(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn flip_rows(pixels: &mut [u8], row_bytes: usize, height: usize) {
    if row_bytes == 0 || height < 2 {
        return;
    }
    let mut top = 0usize;
    let mut bottom = height - 1;
    while top < bottom {
        let (head, rest) = pixels.split_at_mut((top + 1) * row_bytes);
        let top_row = &mut head[top * row_bytes..];
        let bottom_row = &mut rest[(bottom - top - 1) * row_bytes..][..row_bytes];
        top_row.swap_with_slice(bottom_row);
        top += 1;
        bottom -= 1;
    }
}

impl GraphicsCaptureApiHandler for CaptureHandler {
    type Flags = CaptureFlags;
    type Error = HandlerError;

    fn new(ctx: CaptureContext<Self::Flags>) -> Result<Self, Self::Error> {
        let flags = ctx.flags;
        let halt = ctx.halt_handle.clone();
        let video = VideoSettingsBuilder::new(flags.width, flags.height)
            .frame_rate(flags.fps)
            .bitrate(flags.bitrate)
            .sub_type(match flags.codec {
                Codec::H264 => VideoSettingsSubType::H264,
                Codec::Hevc => VideoSettingsSubType::HEVC,
            });

        let audio_spec = flags
            .audio
            .as_ref()
            .map(|audio| audio.spec())
            .or_else(|| flags.mic.as_ref().map(|mic| mic.spec()));
        let audio_settings = match audio_spec {
            Some(spec) => AudioSettingsBuilder::default()
                .bitrate(192_000)
                .sample_rate(spec.sample_rate)
                .channel_count(spec.channels)
                .bit_per_sample(16)
                .disabled(false),
            None => AudioSettingsBuilder::default().disabled(true),
        };

        let encoder = VideoEncoder::new(
            video,
            audio_settings,
            ContainerSettingsBuilder::default(),
            &flags.output,
        )?;
        let counters = encoder.counters();
        let audio_sender = encoder.audio_sender();

        {
            let mut shared = lock_shared(&flags.shared);
            shared.phase = Phase::Recording;
            shared.started_at = Some(Instant::now());
            shared.last_elapsed = Duration::ZERO;
            shared.output = Some(flags.output.clone());
            shared.reset_pause_ledger();
        }

        let output_rate = audio_spec.map(|spec| spec.sample_rate).unwrap_or(0);
        let mic_rate = flags.mic.as_ref().map(|mic| mic.spec().sample_rate).unwrap_or(0);
        let audio_inputs = Arc::new(AudioInputs {
            audio: flags.audio,
            mic: flags.mic,
            output_rate,
            mic_rate,
        });
        let audio_stop = Arc::new(AtomicBool::new(false));
        let audio_started = Arc::new(AtomicBool::new(false));
        let audio_pump = if audio_inputs.enabled() {
            Some(spawn_audio_pump(
                audio_inputs.clone(),
                audio_sender.clone(),
                flags.shared.clone(),
                audio_stop.clone(),
                audio_started.clone(),
            ))
        } else {
            None
        };

        Ok(Self {
            encoder: Some(encoder),
            counters,
            output: flags.output,
            audio_inputs,
            audio_sender,
            audio_stop,
            audio_started,
            audio_pump,
            shared: flags.shared,
            halt,
            target_width: flags.width,
            target_height: flags.height,
            scaler: Scaler::new(),
            buffers: BufferPool::new(),
            pool: None,
            captured_frames: 0,
            pool_exhausted_drops: 0,
            video_epoch: None,
            last_video_ts: -1,
            first_frame_ts: None,
            last_frame_ts: None,
            stats_written: false,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if self.halt.load(Ordering::Relaxed) {
            return Ok(());
        }
        let raw_timestamp = frame.timestamp()?.Duration;
        let (in_pause, paused_overlap) = {
            let shared = lock_shared(&self.shared);
            shared.pause_state_at(raw_timestamp)
        };
        if in_pause {
            return Ok(());
        }
        let epoch = match self.video_epoch {
            Some(epoch) => epoch,
            None => {
                self.video_epoch = Some(raw_timestamp);
                raw_timestamp
            }
        };
        let mut timestamp = raw_timestamp
            .saturating_sub(paused_overlap)
            .saturating_sub(epoch);
        if timestamp <= self.last_video_ts {
            timestamp = self.last_video_ts.saturating_add(1);
        }
        self.last_video_ts = timestamp;
        if self.first_frame_ts.is_none() {
            self.first_frame_ts = Some(raw_timestamp);
        }
        self.last_frame_ts = Some(raw_timestamp);
        self.captured_frames += 1;
        self.audio_started.store(true, Ordering::Relaxed);

        let Some(mut encoder) = self.encoder.take() else {
            return Ok(());
        };
        if self.captured_frames == 1 {
            encoder.set_timestamp_origin(0);
        }
        let result = self.send_frame(&mut encoder, frame, timestamp);
        if let Err(err) = &result {
            lock_shared(&self.shared).phase = Phase::Failed(err.to_string());
        }
        self.encoder = Some(encoder);
        result
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        self.finish_encoder(None);
        Ok(())
    }
}

pub fn start_capture(monitor: Monitor, flags: CaptureFlags) -> Result<Control, String> {
    let interval = Duration::from_nanos(1_000_000_000 / flags.fps.max(1) as u64);
    let cursor = if flags.show_cursor {
        CursorCaptureSettings::WithCursor
    } else {
        CursorCaptureSettings::WithoutCursor
    };
    let settings = Settings::new(
        monitor,
        cursor,
        DrawBorderSettings::WithoutBorder,
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Custom(interval),
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        flags,
    );
    CaptureHandler::start_free_threaded(settings).map_err(|err| err.to_string())
}

fn stop_and_finalize(control: Control, shared: Arc<Mutex<Shared>>) {
    let stop_requested = Instant::now();
    // Halt frame delivery immediately without taking the handler mutex: both the WGC
    // FrameArrived handler and `on_frame_arrived` check this atomic flag.
    control.halt_handle().store(true, Ordering::SeqCst);
    let callback = control.callback();
    let stop_result = control.stop();
    let capture_joined = Instant::now();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut handler = callback.lock();
        handler.finish_encoder(Some(StopTiming {
            stop_requested,
            capture_joined,
        }));
    }));
    if outcome.is_err() {
        let mut shared = lock_shared(&shared);
        if !matches!(shared.phase, Phase::Saved(_) | Phase::Failed(_)) {
            shared.phase = Phase::Failed("Finalize failed unexpectedly".to_string());
        }
    }
    if let Err(err) = stop_result {
        let mut shared = lock_shared(&shared);
        if !matches!(shared.phase, Phase::Saved(_) | Phase::Failed(_)) {
            shared.phase = Phase::Failed(err.to_string());
        }
    }
}

pub fn stop_capture(control: Control, shared: Arc<Mutex<Shared>>) {
    std::thread::spawn(move || {
        stop_and_finalize(control, shared);
    });
}

pub fn stop_capture_blocking(control: Control, shared: Arc<Mutex<Shared>>) {
    stop_and_finalize(control, shared);
}
