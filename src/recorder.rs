use std::error::Error;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::audio::SystemAudio;
use crate::gpu_scale::{GpuScaleError, GpuScaler};
use crate::mic::{Microphone, mix_pcm, resample_to_stereo};
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows_capture::capture::{CaptureControl, Context as CaptureContext, GraphicsCaptureApiHandler};
use windows_capture::d3d11::SendDirectX;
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
const SCALED_POOL_SLOTS_SMALL: usize = 6;
const SCALED_POOL_SLOTS_LARGE: usize = 10;
const LARGE_FRAME_BYTES: u64 = 16 * 1024 * 1024;
const MAX_RETAINED_BUFFERS: usize = 2;
const AUDIO_PUMP_INTERVAL: Duration = Duration::from_millis(8);
const AUDIO_SILENCE_AFTER: Duration = Duration::from_millis(25);
const AUDIO_BLOCK_ALIGN: usize = 4;
const TICKS_PER_SECOND: i128 = 10_000_000;

/// Carries the selected monitor's refresh rate from `start_capture` into `CaptureHandler::new`
/// without altering the public `CaptureFlags` layout.
static PENDING_PANEL_HZ: AtomicU32 = AtomicU32::new(0);

/// Integer-rational frame pacer driven by WGC `SystemRelativeTime` (100 ns ticks).
///
/// On high-refresh panels (e.g. 144 Hz), WGC `MinimumUpdateInterval` rounds requested
/// intervals up to an integer multiple of vsync periods (quantizing 60 fps -> 48 fps and
/// 120 fps -> 72 fps). Leaving WGC unthrottled and selecting the closest frame to each
/// ideal `k / target_fps` slot hits the exact average cadence with minimal judder
/// (±0.5 vsync), while emitting CFR-aligned timestamps prevents Media Foundation's
/// zero-order-hold converter from duplicating or dropping boundary frames.
struct FramePacer {
    target_fps: u32,
    panel_hz: u32,
    half_vsync_ticks: i128,
    enabled: bool,
    next_slot: i64,
}

impl FramePacer {
    fn new(target_fps: u32, panel_hz: u32) -> Self {
        let enabled = target_fps > 0 && panel_hz > target_fps;
        let half_vsync_ticks = if enabled {
            TICKS_PER_SECOND / (2 * i128::from(panel_hz))
        } else {
            0
        };
        Self {
            target_fps,
            panel_hz,
            half_vsync_ticks,
            enabled,
            next_slot: 0,
        }
    }

    /// Returns `Some(output_ts_100ns)` if the frame at pause-adjusted relative time
    /// `adjusted_ts` (100 ns ticks, `>= 0`) should be encoded, or `None` to skip it.
    fn accept(&mut self, adjusted_ts: i64) -> Option<i64> {
        if !self.enabled {
            return Some(adjusted_ts);
        }
        let ts = i128::from(adjusted_ts.max(0));
        let fps = i128::from(self.target_fps);
        let nearest_slot = ((ts + self.half_vsync_ticks) * fps / TICKS_PER_SECOND) as i64;
        if nearest_slot < self.next_slot {
            return None;
        }
        // When jitter pushes two consecutive vsyncs to opposite sides of a slot boundary
        // (e.g. slot 6 then slot 8, skipping 7), emit `next_slot` (7) instead of leaping ahead
        // so the stream preserves the full target rate with zero drift. Only fast-forward when
        // at least one full frame period has genuinely elapsed (idle/static desktop gap).
        let emit_slot = if nearest_slot >= self.next_slot + 2 {
            nearest_slot
        } else {
            self.next_slot
        };
        self.next_slot = emit_slot + 1;
        let paced_ts = (i128::from(emit_slot) * TICKS_PER_SECOND / fps) as i64;
        Some(paced_ts)
    }
}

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
    pub last_encoded_frames: u64,
    pub last_dropped_frames: u64,
    pub paused: bool,
    paused_at: Option<Instant>,
    paused_total: Duration,
    pause_intervals: Vec<(i64, i64)>,
    paused_at_ticks: Option<i64>,
    pub(crate) cancel_requested: bool,
    pub(crate) finalize_done: bool,
}

impl Shared {
    pub fn new() -> Self {
        Self {
            phase: Phase::Idle,
            started_at: None,
            last_elapsed: Duration::ZERO,
            output: None,
            last_encoded_frames: 0,
            last_dropped_frames: 0,
            paused: false,
            paused_at: None,
            paused_total: Duration::ZERO,
            pause_intervals: Vec::new(),
            paused_at_ticks: None,
            cancel_requested: false,
            finalize_done: false,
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

struct GpuScalerPath {
    scaler: GpuScaler,
    format: DXGI_FORMAT,
    pool: SurfacePool,
    src_copy: Option<SendDirectX<ID3D11Texture2D>>,
    use_src_copy: bool,
}

#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl Send for GpuScalerPath {}

impl GpuScalerPath {
    fn new(frame: &Frame, src_width: u32, src_height: u32, dst_width: u32, dst_height: u32) -> Option<Self> {
        let format = frame.desc().Format;
        let scaler =
            GpuScaler::new(frame.device(), frame.device_context(), src_width, src_height, dst_width, dst_height)
                .ok()?;
        let dst_bytes = u64::from(dst_width) * u64::from(dst_height) * 4;
        let slots = if dst_bytes > LARGE_FRAME_BYTES { SCALED_POOL_SLOTS_LARGE } else { SCALED_POOL_SLOTS_SMALL };
        let pool = SurfacePool::new(frame.device(), frame.device_context(), dst_width, dst_height, format, slots);
        Some(Self {
            scaler,
            format,
            pool,
            src_copy: None,
            use_src_copy: false,
        })
    }

    fn matches(&self, src_width: u32, src_height: u32, dst_width: u32, dst_height: u32, format: DXGI_FORMAT) -> bool {
        self.scaler.src_size() == (src_width, src_height)
            && self.scaler.dst_size() == (dst_width, dst_height)
            && self.format == format
    }

    fn ensure_src_copy(&mut self, frame: &Frame) -> Result<(), windows::core::Error> {
        if self.src_copy.is_none() {
            let (src_width, src_height) = self.scaler.src_size();
            let desc = D3D11_TEXTURE2D_DESC {
                Width: src_width,
                Height: src_height,
                MipLevels: 1,
                ArraySize: 1,
                Format: self.format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut texture = None;
            unsafe { frame.device().CreateTexture2D(&desc, None, Some(&mut texture))? };
            let texture =
                texture.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_OUTOFMEMORY))?;
            self.src_copy = Some(SendDirectX::new(texture));
        }
        Ok(())
    }

    fn send_scaled(
        &mut self,
        encoder: &mut VideoEncoder,
        frame: &Frame,
        timestamp: i64,
        halt: &AtomicBool,
        counters: &EncoderCounters,
        pool_exhausted_drops: &mut u64,
    ) -> Result<bool, HandlerError> {
        if halt.load(Ordering::Relaxed) {
            return Ok(true);
        }
        let Some(lease) = self.pool.acquire() else {
            *pool_exhausted_drops += 1;
            counters.dropped_frames.fetch_add(1, Ordering::Relaxed);
            return Ok(true);
        };
        let context = frame.device_context();
        let mut source = frame.as_raw_texture();
        if self.use_src_copy {
            if self.ensure_src_copy(frame).is_err() {
                return Ok(false);
            }
            let copy = &self.src_copy.as_ref().expect("source copy created above").0;
            unsafe { context.CopyResource(copy, frame.as_raw_texture()) };
            source = copy;
        }
        match self.scaler.scale(source, lease.texture()) {
            Ok(()) => {}
            Err(GpuScaleError::UnusableUsage { .. }) if !self.use_src_copy => {
                self.use_src_copy = true;
                if self.ensure_src_copy(frame).is_err() {
                    return Ok(false);
                }
                let copy = &self.src_copy.as_ref().expect("source copy created above").0;
                unsafe { context.CopyResource(copy, frame.as_raw_texture()) };
                if self.scaler.scale(copy, lease.texture()).is_err() {
                    return Ok(false);
                }
            }
            Err(_) => return Ok(false),
        }
        unsafe { context.Flush() };
        if halt.load(Ordering::Relaxed) {
            return Ok(true);
        }
        encoder.try_send_surface(lease, timestamp)?;
        Ok(true)
    }
}

/// Scaled-output backend: the GPU CatmullRom scaler with a pooled Direct3D surface sample path,
/// falling back to the CPU CatmullRom path when the GPU scaler cannot initialize or run.
struct Scaler {
    cpu: CpuScaler,
    gpu: Option<GpuScalerPath>,
    gpu_attempted: bool,
}

impl Scaler {
    fn new() -> Self {
        Self { cpu: CpuScaler::new(), gpu: None, gpu_attempted: false }
    }

    fn mode(&self) -> &'static str {
        if self.gpu.is_some() {
            "gpu"
        } else if self.gpu_attempted {
            "cpu_fallback"
        } else {
            "cpu"
        }
    }

    fn pool_stats(&self) -> (usize, u64) {
        self.gpu
            .as_ref()
            .map(|gpu| (gpu.pool.allocated_slots(), gpu.pool.busy_skips()))
            .unwrap_or((0, 0))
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
        counters: &EncoderCounters,
        pool_exhausted_drops: &mut u64,
    ) -> Result<(), HandlerError> {
        let source_width = frame.width();
        let source_height = frame.height();
        if source_width == 0 || source_height == 0 || halt.load(Ordering::Relaxed) {
            return Ok(());
        }
        let format = frame.desc().Format;
        if self
            .gpu
            .as_ref()
            .is_some_and(|gpu| !gpu.matches(source_width, source_height, target_width, target_height, format))
        {
            self.gpu = None;
            self.gpu_attempted = false;
        }
        if self.gpu.is_none() && !self.gpu_attempted {
            self.gpu_attempted = true;
            self.gpu = GpuScalerPath::new(frame, source_width, source_height, target_width, target_height);
        }
        if let Some(gpu) = self.gpu.as_mut() {
            match gpu.send_scaled(encoder, frame, timestamp, halt, counters, pool_exhausted_drops) {
                Ok(true) => return Ok(()),
                Ok(false) => self.gpu = None,
                Err(err) => return Err(err),
            }
        }
        self.cpu.send_scaled(encoder, frame, timestamp, target_width, target_height, buffers, halt)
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
    scaler_mode: &'static str,
    encoder_info: String,
    buffers: BufferPool,
    pool: Option<SurfacePool>,
    captured_frames: u64,
    paced_skips: u64,
    pool_exhausted_drops: u64,
    pacer: FramePacer,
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
        self.encoder_info = encoder.encoder_info();
        let finalize_started = Instant::now();
        self.stop_audio_pump();
        let failed_before = matches!(lock_shared(&self.shared).phase, Phase::Failed(_));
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
        let dropped_frames = self.counters.dropped_frames.load(Ordering::Relaxed);
        let had_frames = encoded_frames > 0;
        let output = self.output.clone();
        if !had_frames || result.is_err() || failed_before {
            let _ = std::fs::remove_file(&output);
        }
        {
            let mut shared = lock_shared(&self.shared);
            shared.last_elapsed = final_elapsed;
            shared.last_encoded_frames = encoded_frames;
            shared.last_dropped_frames = dropped_frames;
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
            shared.finalize_done = true;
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
        let (mut pool_slots, mut pool_skips) = self
            .pool
            .as_ref()
            .map(|pool| (pool.allocated_slots(), pool.busy_skips()))
            .unwrap_or((0, 0));
        let (scaled_slots, scaled_skips) = self.scaler.pool_stats();
        pool_slots += scaled_slots;
        pool_skips += scaled_skips;
        let json = format!(
            "{{\n  \"captured_frames\": {},\n  \"encoded_frames\": {},\n  \"dropped_frames\": {},\n  \"paced_skips\": {},\n  \"panel_hz\": {},\n  \"target_fps\": {},\n  \"encoder_info\": \"{}\",\n  \"queue_max_depth\": {},\n  \"stop_request_to_capture_joined_ms\": {:.3},\n  \"finalize_ms\": {:.3},\n  \"first_frame_ts\": {},\n  \"last_frame_ts\": {},\n  \"output_path\": \"{}\",\n  \"pool_slots_allocated\": {},\n  \"pool_busy_skips\": {},\n  \"pool_exhausted_drops\": {},\n  \"scaler_mode\": \"{}\",\n  \"audio_chunks_sent\": {},\n  \"audio_dropped_bytes\": {},\n  \"capture_joined_to_finalize_start_ms\": {:.3},\n  \"transcode_finalize_ms\": {:.3},\n  \"video_events\": {},\n  \"audio_events\": {},\n  \"video_in_flight_max\": {},\n  \"audio_in_flight_max\": {},\n  \"video_requests\": {}\n}}\n",
            self.captured_frames,
            self.counters.encoded_frames.load(Ordering::Relaxed),
            self.counters.dropped_frames.load(Ordering::Relaxed),
            self.paced_skips,
            self.pacer.panel_hz,
            self.pacer.target_fps,
            escape_json(&self.encoder_info),
            self.counters.queue_max_depth.load(Ordering::Relaxed),
            stop_to_joined_ms,
            finalize_ms,
            self.first_frame_ts.unwrap_or(0),
            self.last_frame_ts.unwrap_or(0),
            escape_json(&output.to_string_lossy()),
            pool_slots,
            pool_skips,
            self.pool_exhausted_drops,
            self.scaler_mode,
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

    /// Marks a frame-processing failure terminal without clobbering an in-progress stop, then
    /// stops the audio pump and finalizes/removes any partial output.
    fn fail_frame(&mut self, message: String) -> HandlerError {
        let phase = {
            let mut shared = lock_shared(&self.shared);
            let phase = shared.phase.clone();
            if !matches!(phase, Phase::Stopping | Phase::Saved(_) | Phase::Failed(_)) {
                shared.phase = Phase::Failed(message.clone());
            }
            phase
        };
        match phase {
            Phase::Stopping | Phase::Saved(_) | Phase::Failed(_) => self.stop_audio_pump(),
            _ => self.finish_encoder(None),
        }
        Box::new(std::io::Error::other(message))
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
            let result = self.scaler.send_scaled(
                encoder,
                frame,
                timestamp,
                self.target_width,
                self.target_height,
                &self.buffers,
                &self.halt,
                &self.counters,
                &mut self.pool_exhausted_drops,
            );
            self.scaler_mode = self.scaler.mode();
            result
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
        if self.encoder.is_some() {
            self.finish_encoder(None);
        } else {
            self.stop_audio_pump();
        }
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
        if lock_shared(&flags.shared).cancel_requested {
            return Err(Box::new(std::io::Error::other("Startup cancelled")));
        }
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
        )
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&flags.output);
        })?;
        if lock_shared(&flags.shared).cancel_requested {
            drop(encoder);
            let _ = std::fs::remove_file(&flags.output);
            return Err(Box::new(std::io::Error::other("Startup cancelled")));
        }
        let counters = encoder.counters();
        let audio_sender = encoder.audio_sender();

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

        let panel_hz = PENDING_PANEL_HZ.swap(0, Ordering::AcqRel);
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
            scaler_mode: "native",
            encoder_info: String::new(),
            buffers: BufferPool::new(),
            pool: None,
            captured_frames: 0,
            paced_skips: 0,
            pool_exhausted_drops: 0,
            pacer: FramePacer::new(flags.fps, panel_hz),
            video_epoch: None,
            last_video_ts: -1,
            first_frame_ts: None,
            last_frame_ts: None,
            stats_written: false,
        })
    }

    fn on_started(&mut self) {
        let mut shared = lock_shared(&self.shared);
        shared.phase = Phase::Recording;
        shared.started_at = Some(Instant::now());
        shared.last_elapsed = Duration::ZERO;
        shared.last_encoded_frames = 0;
        shared.last_dropped_frames = 0;
        shared.output = Some(self.output.clone());
        shared.reset_pause_ledger();
        shared.cancel_requested = false;
        shared.finalize_done = false;
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if self.halt.load(Ordering::Relaxed) {
            return Ok(());
        }
        // Let the direct IMFSinkWriter backend finish device-manager setup and BeginWriting()
        // before anchoring the timeline, starting audio, or leasing SurfacePool slots.
        if let Some(encoder) = self.encoder.as_mut()
            && !encoder.is_ready()
        {
            if let Err(err) = encoder.warm_up_with_frame(frame) {
                let message = err.to_string();
                let _ = self.fail_frame(message);
                return Err(err.into());
            }
            return Ok(());
        }
        let raw_timestamp = match frame.timestamp() {
            Ok(ts) => ts.Duration,
            Err(err) => {
                let message = err.to_string();
                let _ = self.fail_frame(message);
                return Err(err.into());
            }
        };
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
                let epoch = raw_timestamp.saturating_sub(paused_overlap);
                self.video_epoch = Some(epoch);
                epoch
            }
        };
        let adjusted_ts = raw_timestamp
            .saturating_sub(paused_overlap)
            .saturating_sub(epoch)
            .max(0);
        let Some(mut timestamp) = self.pacer.accept(adjusted_ts) else {
            self.paced_skips += 1;
            return Ok(());
        };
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
        self.encoder = Some(encoder);
        if let Err(err) = result {
            let message = err.to_string();
            let _ = self.fail_frame(message);
            return Err(err);
        }
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        self.finish_encoder(None);
        Ok(())
    }
}

pub fn start_capture(monitor: Monitor, flags: CaptureFlags) -> Result<Control, String> {
    let panel_hz = monitor.refresh_rate().unwrap_or(0);
    PENDING_PANEL_HZ.store(panel_hz, Ordering::Release);
    let min_interval = if panel_hz > 1 {
        // Windows 11 leaves `MinUpdateInterval` defaulted to ~16.67 ms (60 Hz), which rounds
        // up to 3x vsync (48.0 Hz) on a 144 Hz panel. Request 0.75x panel vsync (nonzero so
        // WinRT never interprets 0 as "default", and below 1x vsync so jitter never skips a
        // frame to 2x vsync) and let `FramePacer` select the exact target cadence.
        let vsync_ns = 1_000_000_000u64 / u64::from(panel_hz);
        let interval_ns = vsync_ns.saturating_sub(vsync_ns / 4).max(1);
        MinimumUpdateIntervalSettings::Custom(Duration::from_nanos(interval_ns))
    } else {
        MinimumUpdateIntervalSettings::Custom(Duration::from_nanos(
            1_000_000_000 / flags.fps.max(1) as u64,
        ))
    };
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
        min_interval,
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

#[cfg(test)]
mod tests {
    use super::{FramePacer, TICKS_PER_SECOND};

    fn simulate_vsyncs(panel_hz: f64, target_fps: u32, seconds: u32, jitter_ticks: &[i64]) -> (Vec<i64>, Vec<i64>) {
        let mut pacer = FramePacer::new(target_fps, panel_hz.round() as u32);
        let total = (panel_hz * seconds as f64).round() as usize;
        let mut accepted_in = Vec::new();
        let mut accepted_out = Vec::new();
        for i in 0..total {
            let base = ((i as f64) * (TICKS_PER_SECOND as f64) / panel_hz).round() as i64;
            let jitter = if jitter_ticks.is_empty() { 0 } else { jitter_ticks[i % jitter_ticks.len()] };
            let ts = (base + jitter).max(0);
            if let Some(out) = pacer.accept(ts) {
                accepted_in.push(ts);
                accepted_out.push(out);
            }
        }
        (accepted_in, accepted_out)
    }

    #[test]
    fn pacer_hits_exact_target_rates_on_144hz() {
        for &target in &[30u32, 60, 120, 144] {
            let (accepted_in, accepted_out) = simulate_vsyncs(144.0, target, 5, &[]);
            assert_eq!(accepted_out.len(), (target * 5) as usize, "target {target} fps on 144 Hz");
            for pair in accepted_out.windows(2) {
                assert!(pair[1] > pair[0], "timestamps must be strictly monotonic at {target} fps");
            }
            if target < 144 {
                let half_vsync = (TICKS_PER_SECOND / (2 * 144)) as i64;
                for (&inp, &out) in accepted_in.iter().zip(accepted_out.iter()) {
                    assert!(
                        (inp - out).abs() <= half_vsync + 1,
                        "target {target} fps: |{inp} - {out}| exceeds half-vsync ({half_vsync})"
                    );
                }
            }
        }
    }

    #[test]
    fn pacer_handles_jitter_and_fractional_refresh() {
        let jitter = [0, 8_000, -7_500, 4_000, -9_000, 11_000, -5_000];
        for &target in &[30u32, 60, 120] {
            let (_, accepted_out) = simulate_vsyncs(144.0, target, 10, &jitter);
            let expected = (target * 10) as i64;
            let got = accepted_out.len() as i64;
            assert!((got - expected).abs() <= 1, "target {target} fps with jitter: got {got}, expected {expected}");
            for pair in accepted_out.windows(2) {
                assert!(pair[1] > pair[0]);
            }
        }
        // 143.98 Hz -> 144 fps and 59.94 Hz -> 60 fps must never drop frames.
        let (_, out_144) = simulate_vsyncs(143.98, 144, 5, &[]);
        assert_eq!(out_144.len(), (143.98_f64 * 5.0).round() as usize);
        let (_, out_60) = simulate_vsyncs(59.94, 60, 5, &[]);
        assert_eq!(out_60.len(), (59.94_f64 * 5.0).round() as usize);
    }

    #[test]
    fn pacer_snaps_after_idle_gap_and_unknown_refresh() {
        let mut pacer = FramePacer::new(60, 144);
        assert_eq!(pacer.accept(0), Some(0));
        assert_eq!(pacer.accept(69_444), None);
        // 0.5 s idle gap: next frame snaps to slot 30 (500 ms), no burst catch-up.
        assert_eq!(pacer.accept(5_000_000), Some(5_000_000));
        assert_eq!(pacer.accept(5_069_444), None);
        // Unknown refresh rate passes through monotonically without skipping.
        let mut unknown = FramePacer::new(60, 0);
        assert_eq!(unknown.accept(0), Some(0));
        assert_eq!(unknown.accept(10_000), Some(10_000));
    }

    #[test]
    fn pacer_handles_240hz_and_60hz_panels() {
        let (_, out_240_60) = simulate_vsyncs(240.0, 60, 5, &[]);
        assert_eq!(out_240_60.len(), 300);
        let (_, out_240_120) = simulate_vsyncs(240.0, 120, 5, &[]);
        assert_eq!(out_240_120.len(), 600);
        let (_, out_60_30) = simulate_vsyncs(60.0, 30, 5, &[]);
        assert_eq!(out_60_30.len(), 150);
    }
}
