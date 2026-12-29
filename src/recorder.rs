use std::error::Error;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::audio::SystemAudio;
use crate::mic::{Microphone, mix_pcm, resample_to_stereo};
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use windows_capture::capture::{CaptureControl, Context as CaptureContext, GraphicsCaptureApiHandler};
use windows_capture::encoder::{
    AudioSettingsBuilder, ContainerSettingsBuilder, VideoEncoder, VideoSettingsBuilder,
    VideoSettingsSubType,
};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};

pub type HandlerError = Box<dyn Error + Send + Sync>;
pub type Control = CaptureControl<CaptureHandler, HandlerError>;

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
    }

    pub fn resume(&mut self) {
        if !matches!(self.phase, Phase::Recording) || !self.paused {
            return;
        }
        if let Some(at) = self.paused_at.take() {
            self.paused_total += at.elapsed();
        }
        self.paused = false;
    }

    pub fn is_paused(&self) -> bool {
        self.paused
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

pub struct CaptureHandler {
    encoder: Option<VideoEncoder>,
    output: PathBuf,
    audio: Option<SystemAudio>,
    mic: Option<Microphone>,
    output_rate: u32,
    mic_rate: u32,
    shared: Arc<Mutex<Shared>>,
    target_width: u32,
    target_height: u32,
    resizer: Resizer,
    resize_options: ResizeOptions,
    source_scratch: Vec<u8>,
    native_scratch: Vec<u8>,
    scaled: Image<'static>,
    paused_at: Option<Instant>,
    paused_total: Duration,
    frames_sent: u64,
}

impl CaptureHandler {
    fn pull_audio(&mut self) -> Vec<u8> {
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

    fn finish_encoder(&mut self) {
        let Some(mut encoder) = self.encoder.take() else {
            return;
        };
        let (final_elapsed, paused) = {
            let shared = self.shared.lock().unwrap();
            (shared.elapsed(), self.paused_at.is_some() || shared.paused)
        };
        let pending = self.pull_audio();
        if !paused && !pending.is_empty() {
            let _ = encoder.send_audio_buffer(&pending, 0);
        }
        let had_frames = self.frames_sent > 0;
        let result = encoder.finish();
        let output = self.output.clone();
        if !had_frames || result.is_err() {
            let _ = std::fs::remove_file(&output);
        }
        let mut shared = self.shared.lock().unwrap();
        shared.last_elapsed = final_elapsed;
        shared.started_at = None;
        shared.paused = false;
        shared.paused_at = None;
        shared.paused_total = Duration::ZERO;
        if matches!(shared.phase, Phase::Failed(_)) {
            return;
        }
        shared.phase = if !had_frames {
            Phase::Failed("Nothing was recorded".to_string())
        } else {
            match result {
                Ok(()) => Phase::Saved(output),
                Err(err) => Phase::Failed(err.to_string()),
            }
        };
    }

    fn send_frame(
        &mut self,
        encoder: &mut VideoEncoder,
        frame: &mut Frame,
    ) -> Result<(), HandlerError> {
        let raw_timestamp = frame.timestamp()?.Duration;
        let timestamp = shifted_timestamp(raw_timestamp, self.paused_total);
        let native = frame.width() == self.target_width && frame.height() == self.target_height;
        if native {
            self.send_native_frame_buffer(encoder, frame, timestamp)
        } else {
            self.send_scaled_frame(encoder, frame, timestamp)
        }
    }

    fn send_scaled_frame(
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

        {
            let buffer = frame.buffer()?;
            let packed = buffer.as_nopadding_buffer(&mut self.source_scratch);
            let source = ImageRef::new(source_width, source_height, packed, PixelType::U8x4)?;
            self.resizer
                .resize(&source, &mut self.scaled, &self.resize_options)?;
        }

        flip_rows(
            self.scaled.buffer_mut(),
            self.target_width as usize * 4,
            self.target_height as usize,
        );

        encoder.send_frame_buffer(self.scaled.buffer(), timestamp)?;
        Ok(())
    }

    fn send_native_frame_buffer(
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

        {
            let buffer = frame.buffer()?;
            let packed = buffer.as_nopadding_buffer(&mut self.source_scratch);
            self.native_scratch.clear();
            self.native_scratch.extend_from_slice(packed);
        }

        flip_rows(&mut self.native_scratch, width as usize * 4, height as usize);
        encoder.send_frame_buffer(&self.native_scratch, timestamp)?;
        Ok(())
    }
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

fn shifted_timestamp(raw_timestamp: i64, paused_total: Duration) -> i64 {
    let paused_ticks = (paused_total.as_nanos() / 100) as i128;
    let shifted = raw_timestamp as i128 - paused_ticks;
    shifted.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

impl GraphicsCaptureApiHandler for CaptureHandler {
    type Flags = CaptureFlags;
    type Error = HandlerError;

    fn new(ctx: CaptureContext<Self::Flags>) -> Result<Self, Self::Error> {
        let flags = ctx.flags;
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

        {
            let mut shared = flags.shared.lock().unwrap();
            shared.phase = Phase::Recording;
            shared.started_at = Some(Instant::now());
            shared.last_elapsed = Duration::ZERO;
            shared.output = Some(flags.output.clone());
            shared.paused = false;
            shared.paused_at = None;
            shared.paused_total = Duration::ZERO;
        }

        let output_rate = audio_spec.map(|spec| spec.sample_rate).unwrap_or(0);
        let mic_rate = flags.mic.as_ref().map(|mic| mic.spec().sample_rate).unwrap_or(0);

        if let Some(audio) = &flags.audio {
            let _ = audio.take_samples();
        }
        if let Some(mic) = &flags.mic {
            let _ = mic.take_samples();
        }

        Ok(Self {
            encoder: Some(encoder),
            output: flags.output,
            audio: flags.audio,
            mic: flags.mic,
            output_rate,
            mic_rate,
            shared: flags.shared,
            target_width: flags.width,
            target_height: flags.height,
            resizer: Resizer::new(),
            resize_options: ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::CatmullRom)),
            source_scratch: Vec::new(),
            native_scratch: Vec::new(),
            scaled: Image::new(flags.width, flags.height, PixelType::U8x4),
            paused_at: None,
            paused_total: Duration::ZERO,
            frames_sent: 0,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if self.shared.lock().unwrap().paused {
            if self.paused_at.is_none() {
                self.paused_at = Some(Instant::now());
            }
            if let Some(audio) = &self.audio {
                let _ = audio.take_samples();
            }
            if let Some(mic) = &self.mic {
                let _ = mic.take_samples();
            }
            return Ok(());
        }
        if let Some(at) = self.paused_at.take() {
            self.paused_total += at.elapsed();
        }

        let Some(mut encoder) = self.encoder.take() else {
            return Ok(());
        };
        let mut result = self.send_frame(&mut encoder, frame);
        if result.is_ok() {
            self.frames_sent += 1;
            let chunk = self.pull_audio();
            if !chunk.is_empty() {
                result = encoder.send_audio_buffer(&chunk, 0).map_err(Into::into);
            }
        }
        if let Err(err) = &result {
            self.shared.lock().unwrap().phase = Phase::Failed(err.to_string());
        }
        self.encoder = Some(encoder);
        result
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        self.finish_encoder();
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

pub fn stop_capture(control: Control, shared: Arc<Mutex<Shared>>) {
    std::thread::spawn(move || {
        let callback = control.callback();
        {
            let mut handler = callback.lock();
            handler.finish_encoder();
        }
        if let Err(err) = control.stop() {
            let mut shared = shared.lock().unwrap();
            if !matches!(shared.phase, Phase::Saved(_) | Phase::Failed(_)) {
                shared.phase = Phase::Failed(err.to_string());
            }
        }
    });
}

pub fn stop_capture_blocking(control: Control, shared: Arc<Mutex<Shared>>) {
    let callback = control.callback();
    {
        let mut handler = callback.lock();
        handler.finish_encoder();
    }
    if let Err(err) = control.stop() {
        let mut shared = shared.lock().unwrap();
        if !matches!(shared.phase, Phase::Saved(_) | Phase::Failed(_)) {
            shared.phase = Phase::Failed(err.to_string());
        }
    }
}
