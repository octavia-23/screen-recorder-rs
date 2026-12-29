use std::collections::VecDeque;
use std::fs::{self, File};
use std::path::Path;
use std::sync::atomic::{self, AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use parking_lot::{Condvar, Mutex};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::DirectX::Direct3D11::IDirect3DSurface;
use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapEncoder, BitmapPixelFormat};
use windows::Media::Core::{
    AudioStreamDescriptor, IMediaStreamDescriptor, MediaStreamSample, MediaStreamSource,
    MediaStreamSourceSampleRequestedEventArgs, MediaStreamSourceStartingEventArgs, VideoStreamDescriptor,
};
use windows::Media::MediaProperties::{
    AudioEncodingProperties, ContainerEncodingProperties, MediaEncodingProfile, MediaEncodingSubtypes,
    VideoEncodingProperties,
};
use windows::Media::Transcoding::MediaTranscoder;
use windows::Security::Cryptography::CryptographicBuffer;
use windows::Storage::Streams::{DataReader, IRandomAccessStream, InMemoryRandomAccessStream};
use windows::Storage::{FileAccessMode, StorageFile};
use windows::System::Threading::{ThreadPool, WorkItemHandler, WorkItemOptions, WorkItemPriority};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    ID3D11Device, ID3D11RenderTargetView, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGISurface;
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11SurfaceFromDXGISurface;
use windows::core::{HSTRING, Interface};

use crate::d3d11::SendDirectX;
use crate::frame::Frame;
use crate::settings::ColorFormat;
use crate::surface_pool::SurfaceLease;




const FINALIZE_TIMEOUT: Duration = Duration::from_secs(8);
const VIDEO_QUEUE_CAPACITY_SMALL: usize = 3;
const VIDEO_QUEUE_CAPACITY_LARGE: usize = 8;
const VIDEO_FRAME_LARGE_BYTES: u64 = 16 * 1024 * 1024;
const AUDIO_MAX_CHUNKS: usize = 32;
const AUDIO_MAX_BYTES: usize = 512 * 1024;
const AUDIO_MAX_CHUNK_BYTES: usize = 256 * 1024;

/// Runtime counters for the encoder pipeline, shared between the encoder and its caller.
#[derive(Default)]
pub struct EncoderCounters {
    /// Video samples actually handed to the media stream source (`SetSample`).
    pub encoded_frames: AtomicU64,
    /// Video frames dropped because the bounded queue was full or the surface pool ran dry.
    pub dropped_frames: AtomicU64,
    /// Highest observed depth of the bounded video queue.
    pub queue_max_depth: AtomicU64,
    /// `MediaStreamSample::Processed` notifications received for Direct3D surface samples.
    pub processed_frames: AtomicU64,
    /// Audio chunks handed to the media stream source.
    pub audio_chunks_sent: AtomicU64,
    /// Audio bytes dropped because the bounded audio queue overflowed.
    pub audio_dropped_bytes: AtomicU64,
    /// Time spent inside `finish()` waiting for the transcoder to finalize, in nanoseconds.
    pub transcode_finalize_nanos: AtomicU64,
    /// Number of video `SampleRequested` work items started.
    pub video_requests: AtomicU64,
    /// Time video handlers spent waiting for a queued frame, in nanoseconds.
    pub video_wait_nanos: AtomicU64,
    /// Time video handlers spent creating the media sample, in nanoseconds.
    pub video_create_nanos: AtomicU64,
    /// Time video handlers spent inside `SetSample`, in nanoseconds.
    pub video_set_nanos: AtomicU64,
    /// Number of audio `SampleRequested` work items started.
    pub audio_requests: AtomicU64,
    /// Time audio handlers spent waiting for a queued chunk, in nanoseconds.
    pub audio_wait_nanos: AtomicU64,
    /// Time audio handlers spent inside `SetSample`, in nanoseconds.
    pub audio_set_nanos: AtomicU64,
    /// Number of video SampleRequested events raised by MediaStreamSource.
    pub video_events: AtomicU64,
    /// Number of audio SampleRequested events raised by MediaStreamSource.
    pub audio_events: AtomicU64,
    /// Current/maximum in-flight video work items.
    pub video_in_flight: AtomicU64,
    /// Maximum observed concurrent video work items.
    pub video_in_flight_max: AtomicU64,
    /// Current/maximum in-flight audio work items.
    pub audio_in_flight: AtomicU64,
    /// Maximum observed concurrent audio work items.
    pub audio_in_flight_max: AtomicU64,
}

/// A video frame buffer owned by the encoder queue that is recycled back to a caller pool once
/// its bytes have been copied into a media sample (or the frame is dropped).
pub struct RecycledBuffer {
    /// Tightly packed frame bytes.
    pub bytes: Vec<u8>,
    /// Optional callback invoked with the buffer once the encoder no longer needs it.
    pub recycle: Option<Box<dyn FnOnce(Vec<u8>) + Send>>,
}

impl RecycledBuffer {
    /// Creates a new recyclable buffer with an optional recycle callback.
    #[must_use]
    pub fn new(bytes: Vec<u8>, recycle: Option<Box<dyn FnOnce(Vec<u8>) + Send>>) -> Self {
        Self { bytes, recycle }
    }
}

struct ReleaseToken {
    callback: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl ReleaseToken {
    fn new(callback: Box<dyn FnOnce() + Send>) -> Arc<Self> {
        Arc::new(Self { callback: Mutex::new(Some(callback)) })
    }

    fn release(&self) {
        let callback = self.callback.lock().take();
        if let Some(callback) = callback {
            callback();
        }
    }
}

impl Drop for ReleaseToken {
    fn drop(&mut self) {
        self.release();
    }
}

enum VideoPayload {
    Surface(SendDirectX<IDirect3DSurface>),
    Buffer(Vec<u8>),
}

struct QueuedVideo {
    payload: VideoPayload,
    timestamp: TimeSpan,
    release: Option<Arc<ReleaseToken>>,
    recycler: Option<Box<dyn FnOnce(Vec<u8>) + Send>>,
}

impl QueuedVideo {
    fn discard(self) {
        let Self { payload, release, recycler, .. } = self;
        if let VideoPayload::Buffer(bytes) = payload
            && let Some(recycler) = recycler
        {
            recycler(bytes);
        }
        drop(release);
    }
}

struct VideoQueueState {
    frames: VecDeque<QueuedVideo>,
    closed: bool,
}

struct VideoQueue {
    state: Mutex<VideoQueueState>,
    cv: Condvar,
    capacity: usize,
    counters: Arc<EncoderCounters>,
}

impl VideoQueue {
    fn new(capacity: usize, counters: Arc<EncoderCounters>) -> Self {
        let capacity = capacity.max(1);
        Self {
            state: Mutex::new(VideoQueueState { frames: VecDeque::with_capacity(capacity), closed: false }),
            cv: Condvar::new(),
            capacity,
            counters,
        }
    }

    /// Non-blocking push. When the queue is full the oldest queued frame is evicted so the
    /// encoder always works on the freshest frames and timestamps stay monotonic.
    fn push(&self, frame: QueuedVideo) {
        let evicted = {
            let mut state = self.state.lock();
            if state.closed {
                drop(state);
                frame.discard();
                self.counters.dropped_frames.fetch_add(1, Ordering::Relaxed);
                return;
            }
            let evicted = if state.frames.len() >= self.capacity { state.frames.pop_front() } else { None };
            state.frames.push_back(frame);
            let depth = state.frames.len() as u64;
            self.counters.queue_max_depth.fetch_max(depth, Ordering::Relaxed);
            evicted
        };
        if let Some(evicted) = evicted {
            self.counters.dropped_frames.fetch_add(1, Ordering::Relaxed);
            evicted.discard();
        }
        self.cv.notify_one();
    }

    fn pop_blocking(&self) -> Option<QueuedVideo> {
        let mut state = self.state.lock();
        loop {
            if let Some(frame) = state.frames.pop_front() {
                return Some(frame);
            }
            if state.closed {
                return None;
            }
            self.cv.wait(&mut state);
        }
    }

    fn close(&self) {
        let mut state = self.state.lock();
        state.closed = true;
        drop(state);
        self.cv.notify_all();
    }

}

struct AudioQueueState {
    chunks: VecDeque<(Vec<u8>, TimeSpan)>,
    bytes: usize,
    closed: bool,
}

struct AudioQueue {
    state: Mutex<AudioQueueState>,
    cv: Condvar,
    counters: Arc<EncoderCounters>,
}

impl AudioQueue {
    fn new(counters: Arc<EncoderCounters>) -> Self {
        Self {
            state: Mutex::new(AudioQueueState { chunks: VecDeque::new(), bytes: 0, closed: false }),
            cv: Condvar::new(),
            counters,
        }
    }

    /// Non-blocking bounded push. On overflow the new bytes are coalesced into the newest chunk
    /// when possible; otherwise the oldest chunks are dropped (and counted).
    fn push(&self, bytes: Vec<u8>, timestamp: TimeSpan) {
        if bytes.is_empty() {
            return;
        }
        if bytes.len() > AUDIO_MAX_BYTES {
            self.counters.audio_dropped_bytes.fetch_add(bytes.len() as u64, Ordering::Relaxed);
            return;
        }
        let mut dropped = 0u64;
        {
            let mut state = self.state.lock();
            if state.closed {
                drop(state);
                self.counters.audio_dropped_bytes.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                return;
            }
            while state.bytes + bytes.len() > AUDIO_MAX_BYTES && !state.chunks.is_empty() {
                if let Some((oldest, _)) = state.chunks.pop_front() {
                    state.bytes -= oldest.len();
                    dropped += oldest.len() as u64;
                }
            }
            if state.chunks.len() >= AUDIO_MAX_CHUNKS {
                let can_coalesce = state
                    .chunks
                    .back()
                    .is_some_and(|(back, _)| back.len() + bytes.len() <= AUDIO_MAX_CHUNK_BYTES);
                if can_coalesce {
                    if let Some((back, _)) = state.chunks.back_mut() {
                        back.extend_from_slice(&bytes);
                        state.bytes += bytes.len();
                    }
                } else {
                    if let Some((oldest, _)) = state.chunks.pop_front() {
                        state.bytes -= oldest.len();
                        dropped += oldest.len() as u64;
                    }
                    state.bytes += bytes.len();
                    state.chunks.push_back((bytes, timestamp));
                }
            } else {
                state.bytes += bytes.len();
                state.chunks.push_back((bytes, timestamp));
            }
        }
        if dropped > 0 {
            self.counters.audio_dropped_bytes.fetch_add(dropped, Ordering::Relaxed);
        }
        self.cv.notify_one();
    }

    fn pop_blocking(&self) -> Option<(Vec<u8>, TimeSpan)> {
        let mut state = self.state.lock();
        loop {
            if let Some(chunk) = state.chunks.pop_front() {
                state.bytes -= chunk.0.len();
                return Some(chunk);
            }
            if state.closed {
                return None;
            }
            self.cv.wait(&mut state);
        }
    }

    fn close(&self) {
        let mut state = self.state.lock();
        state.closed = true;
        drop(state);
        self.cv.notify_all();
    }
}

struct VideoConsumer {
    queue: Arc<VideoQueue>,
    request_lock: Mutex<()>,
    counters: Arc<EncoderCounters>,
}

struct AudioConsumer {
    queue: Arc<AudioQueue>,
    request_lock: Mutex<()>,
    counters: Arc<EncoderCounters>,
}

struct DeferralGuard(Mutex<Option<windows::Media::Core::MediaStreamSourceSampleRequestDeferral>>);

impl DeferralGuard {
    fn new(deferral: windows::Media::Core::MediaStreamSourceSampleRequestDeferral) -> Self {
        Self(Mutex::new(Some(deferral)))
    }

    fn complete(&self) {
        let deferral = self.0.lock().take();
        if let Some(deferral) = deferral {
            let _ = deferral.Complete();
        }
    }
}

impl Drop for DeferralGuard {
    fn drop(&mut self) {
        self.complete();
    }
}

/// Cloneable handle for pushing PCM audio into the encoder's bounded audio queue.
/// The timestamp of each chunk is derived from a shared monotonic sample clock.
#[derive(Clone)]
pub struct AudioSender {
    queue: Arc<AudioQueue>,
    audio_block_align: u32,
    audio_sample_rate: u32,
    samples_sent: Arc<AtomicU64>,
}

impl AudioSender {
    /// Queues an owned PCM buffer without blocking. Empty buffers are ignored.
    ///
    /// # Errors
    ///
    /// Currently infallible; returns `Result` for API symmetry with the encoder send methods.
    pub fn send_owned(&self, buffer: Vec<u8>) -> Result<(), VideoEncoderError> {
        if buffer.is_empty() {
            return Ok(());
        }
        let frames_in_buf = (buffer.len() as u32) / self.audio_block_align;
        let audio_ts_ticks = ((self.samples_sent.load(Ordering::Relaxed) as i128) * 10_000_000i128)
            / (self.audio_sample_rate as i128);
        let timestamp = TimeSpan { Duration: audio_ts_ticks as i64 };
        self.queue.push(buffer, timestamp);
        self.samples_sent.fetch_add(u64::from(frames_in_buf), Ordering::Relaxed);
        Ok(())
    }

    /// Queues a copy of a PCM buffer without blocking.
    ///
    /// # Errors
    ///
    /// Currently infallible; returns `Result` for API symmetry with the encoder send methods.
    pub fn send_slice(&self, buffer: &[u8]) -> Result<(), VideoEncoderError> {
        self.send_owned(buffer.to_vec())
    }
}

#[derive(thiserror::Error, Debug)]
/// Errors that can occur when encoding raw buffers to images via [`ImageEncoder`].
pub enum ImageEncoderError {
    /// The provided source pixel format is not supported for image encoding.
    ///
    /// This occurs for formats such as [`crate::settings::ColorFormat::Rgba16F`].
    #[error("This color format is not supported for saving as an image")]
    UnsupportedFormat,
    /// An I/O error occurred while writing the image to disk.
    ///
    /// Wraps [`std::io::Error`].
    #[error("I/O error: {0}")]
    IoError(#[from] std::io::Error),
    /// An integer conversion failed during buffer sizing or Windows API calls.
    ///
    /// Wraps [`std::num::TryFromIntError`].
    #[error("Integer conversion error: {0}")]
    IntConversionError(#[from] std::num::TryFromIntError),
    /// A Windows Runtime/Win32 API call failed.
    ///
    /// Wraps [`windows::core::Error`].
    #[error("Windows API error: {0}")]
    WindowsError(#[from] windows::core::Error),
}

#[derive(Eq, PartialEq, Clone, Copy, Debug)]
/// Supported output image formats for [`crate::encoder::ImageEncoder`].
pub enum ImageFormat {
    /// JPEG (lossy).
    Jpeg,
    /// PNG (lossless).
    Png,
    /// GIF (palette-based).
    Gif,
    /// TIFF (Tagged Image File Format).
    Tiff,
    /// BMP (Bitmap).
    Bmp,
    /// JPEG XR (HD Photo).
    JpegXr,
}

/// Pixel formats supported by the Windows API for image encoding.
#[derive(Eq, PartialEq, Clone, Copy, Debug)]
pub enum ImageEncoderPixelFormat {
    /// 16-bit floating-point RGBA format.
    Rgb16F,
    /// 8-bit unsigned integer BGRA format.
    Bgra8,
    /// 8-bit unsigned integer RGBA format.
    Rgba8,
}

/// Encodes raw image buffers into encoded bytes for common formats.
///
/// Supports saving as PNG, JPEG, GIF, TIFF, BMP, and JPEG XR when the input
/// color format is compatible.
///
/// # Example
/// ```no_run
/// use windows_capture::encoder::{ImageEncoder, ImageEncoderPixelFormat, ImageFormat};
///
/// let width = 320u32;
/// let height = 240u32;
/// // BGRA8 buffer (e.g., from a frame)
/// let bgra = vec![0u8; (width * height * 4) as usize];
///
/// let png_bytes = ImageEncoder::new(ImageFormat::Png, ImageEncoderPixelFormat::Bgra8)
///     .unwrap()
///     .encode(&bgra, width, height)
///     .unwrap();
///
/// std::fs::write("example.png", png_bytes).unwrap();
/// ```
pub struct ImageEncoder {
    encoder: windows::core::GUID,
    pixel_format: BitmapPixelFormat,
}

impl ImageEncoder {
    /// Constructs a new [`ImageEncoder`].
    #[inline]
    pub fn new(format: ImageFormat, pixel_format: ImageEncoderPixelFormat) -> Result<Self, ImageEncoderError> {
        let encoder = match format {
            ImageFormat::Jpeg => BitmapEncoder::JpegEncoderId()?,
            ImageFormat::Png => BitmapEncoder::PngEncoderId()?,
            ImageFormat::Gif => BitmapEncoder::GifEncoderId()?,
            ImageFormat::Tiff => BitmapEncoder::TiffEncoderId()?,
            ImageFormat::Bmp => BitmapEncoder::BmpEncoderId()?,
            ImageFormat::JpegXr => BitmapEncoder::JpegXREncoderId()?,
        };

        let pixel_format = match pixel_format {
            ImageEncoderPixelFormat::Bgra8 => BitmapPixelFormat::Bgra8,
            ImageEncoderPixelFormat::Rgba8 => BitmapPixelFormat::Rgba8,
            ImageEncoderPixelFormat::Rgb16F => BitmapPixelFormat::Rgba16,
        };

        Ok(Self { pixel_format, encoder })
    }

    /// Encodes the provided pixel buffer into the configured output [`ImageFormat`].
    ///
    /// The input buffer must match the specified source [`crate::settings::ColorFormat`]
    /// and dimensions. For packed 8-bit formats (e.g., [`crate::settings::ColorFormat::Bgra8`]),
    /// the buffer length should be `width * height * 4`.
    ///
    /// # Errors
    ///
    /// - [`ImageEncoderError::UnsupportedFormat`] when the source format is unsupported for images
    ///   (e.g., [`crate::settings::ColorFormat::Rgba16F`])
    /// - [`ImageEncoderError::WindowsError`] when Windows Imaging API calls fail
    /// - [`ImageEncoderError::IntConversionError`] on integer conversion failures
    #[inline]
    pub fn encode(&self, image_buffer: &[u8], width: u32, height: u32) -> Result<Vec<u8>, ImageEncoderError> {
        let stream = InMemoryRandomAccessStream::new()?;

        let encoder = BitmapEncoder::CreateAsync(self.encoder, &stream)?.join()?;

        encoder.SetPixelData(
            self.pixel_format,
            BitmapAlphaMode::Premultiplied,
            width,
            height,
            1.0,
            1.0,
            image_buffer,
        )?;
        encoder.FlushAsync()?.join()?;

        let size = stream.Size()?;
        let input = stream.GetInputStreamAt(0)?;
        let reader = DataReader::CreateDataReader(&input)?;
        reader.LoadAsync(size as u32)?.join()?;

        let mut bytes = vec![0u8; size as usize];
        reader.ReadBytes(&mut bytes)?;

        Ok(bytes)
    }
}

#[derive(thiserror::Error, Debug)]
/// Errors emitted by [`VideoEncoder`] during configuration, streaming, or finalization.
pub enum VideoEncoderError {
    /// A Windows Runtime/Win32 API call failed.
    ///
    /// Wraps [`windows::core::Error`].
    #[error("Windows API error: {0}")]
    WindowsError(#[from] windows::core::Error),
    /// Failed to send a video sample into the internal pipeline.
    ///
    /// Typically indicates the internal channel is closed.
    #[error("Failed to send frame: {0}")]
    FrameSendError(#[from] mpsc::SendError<Option<(VideoEncoderSource, TimeSpan)>>),
    /// Failed to send an audio sample into the internal pipeline.
    ///
    /// Typically indicates the internal channel is closed.
    #[error("Failed to send audio: {0}")]
    AudioSendError(#[from] mpsc::SendError<Option<(AudioEncoderSource, TimeSpan)>>),
    /// Video encoding was disabled via [`VideoSettingsBuilder::disabled`].
    #[error("Video encoding is disabled")]
    VideoDisabled,
    /// Audio encoding was disabled via [`AudioSettingsBuilder::disabled`].
    #[error("Audio encoding is disabled")]
    AudioDisabled,
    /// An I/O error occurred during file creation or writing.
    ///
    /// Wraps [`std::io::Error`].
    #[error("I/O error: {0}")]
    IoError(#[from] std::io::Error),
    /// The provided frame color format is unsupported by the encoder path.
    ///
    /// See [`crate::settings::ColorFormat`].
    #[error("Unsupported frame color format: {0:?}")]
    UnsupportedFrameFormat(ColorFormat),
    /// The media transcoder reported an error or did not finalize in time.
    #[error("Transcode failed: {0}")]
    TranscodeFailed(String),
}

unsafe impl Send for VideoEncoderError {}
unsafe impl Sync for VideoEncoderError {}

/// Video sources used by [`VideoEncoder`].
///
/// - For [`VideoEncoderSource::DirectX`], the COM surface pointer is ref-counted; holding the
///   pointer is sufficient.
/// - For [`VideoEncoderSource::Buffer`], the encoder takes ownership of the bytes, allowing callers
///   to return immediately.
pub enum VideoEncoderSource {
    /// A Direct3D surface sample.
    DirectX(SendDirectX<IDirect3DSurface>),
    /// A raw BGRA sample buffer.
    Buffer(Vec<u8>),
}

/// Audio sources used by [`VideoEncoder`]. The encoder takes ownership of the bytes.
pub enum AudioEncoderSource {
    /// Interleaved PCM bytes.
    Buffer(Vec<u8>),
}

struct CachedSurface {
    width: u32,
    height: u32,
    format: ColorFormat,
    texture: SendDirectX<ID3D11Texture2D>,
    surface: SendDirectX<IDirect3DSurface>,
    render_target_view: Option<SendDirectX<ID3D11RenderTargetView>>,
}

/// Builder for configuring video encoder settings.
pub struct VideoSettingsBuilder {
    sub_type: VideoSettingsSubType,
    bitrate: u32,
    width: u32,
    height: u32,
    frame_rate: u32,
    pixel_aspect_ratio: (u32, u32),
    disabled: bool,
}

impl VideoSettingsBuilder {
    /// Constructs a new [`VideoSettingsBuilder`] with required geometry.
    ///
    /// Defaults:
    /// - Subtype: [`VideoSettingsSubType::HEVC`]
    /// - Bitrate: 15 Mbps
    /// - Frame rate: 60 fps
    /// - Pixel aspect ratio: 1:1
    /// - Disabled: false
    pub const fn new(width: u32, height: u32) -> Self {
        Self {
            bitrate: 15_000_000,
            frame_rate: 60,
            pixel_aspect_ratio: (1, 1),
            sub_type: VideoSettingsSubType::HEVC,
            width,
            height,
            disabled: false,
        }
    }

    /// Sets the video codec/subtype (e.g., [`VideoSettingsSubType::HEVC`]).
    pub const fn sub_type(mut self, sub_type: VideoSettingsSubType) -> Self {
        self.sub_type = sub_type;
        self
    }

    /// Sets target bitrate in bits per second.
    pub const fn bitrate(mut self, bitrate: u32) -> Self {
        self.bitrate = bitrate;
        self
    }

    /// Sets target frame width in pixels.
    pub const fn width(mut self, width: u32) -> Self {
        self.width = width;
        self
    }

    /// Sets target frame height in pixels.
    pub const fn height(mut self, height: u32) -> Self {
        self.height = height;
        self
    }

    /// Sets target frame rate (numerator; denominator is fixed to 1).
    pub const fn frame_rate(mut self, frame_rate: u32) -> Self {
        self.frame_rate = frame_rate;
        self
    }

    /// Sets pixel aspect ratio as (numerator, denominator).
    pub const fn pixel_aspect_ratio(mut self, par: (u32, u32)) -> Self {
        self.pixel_aspect_ratio = par;
        self
    }
    /// Disables or enables video encoding.
    ///
    /// When `true`, calls to send frames still succeed but produce no video samples.
    pub const fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    fn build(self) -> Result<(VideoEncodingProperties, bool), VideoEncoderError> {
        let properties = VideoEncodingProperties::new()?;
        properties.SetSubtype(&self.sub_type.to_hstring())?;
        properties.SetBitrate(self.bitrate)?;
        properties.SetWidth(self.width)?;
        properties.SetHeight(self.height)?;
        properties.FrameRate()?.SetNumerator(self.frame_rate)?;
        properties.FrameRate()?.SetDenominator(1)?;
        properties.PixelAspectRatio()?.SetNumerator(self.pixel_aspect_ratio.0)?;
        properties.PixelAspectRatio()?.SetDenominator(self.pixel_aspect_ratio.1)?;
        Ok((properties, self.disabled))
    }
}

/// Builder for configuring audio encoder settings.
pub struct AudioSettingsBuilder {
    bitrate: u32,
    channel_count: u32,
    sample_rate: u32,
    bit_per_sample: u32,
    sub_type: AudioSettingsSubType,
    disabled: bool,
}

impl AudioSettingsBuilder {
    /// Constructs a new [`AudioSettingsBuilder`] with common defaults.
    ///
    /// Defaults:
    /// - Bitrate: 192 kbps
    /// - Channels: 2
    /// - Sample rate: 48 kHz
    /// - Bits per sample: 16
    /// - Subtype: [`AudioSettingsSubType::AAC`]
    /// - Disabled: false
    pub const fn new() -> Self {
        Self {
            bitrate: 192_000,
            channel_count: 2,
            sample_rate: 48_000,
            bit_per_sample: 16,
            sub_type: AudioSettingsSubType::AAC,
            disabled: false,
        }
    }
    /// Sets audio bitrate in bits per second.
    pub const fn bitrate(mut self, bitrate: u32) -> Self {
        self.bitrate = bitrate;
        self
    }
    /// Sets number of interleaved channels.
    pub const fn channel_count(mut self, channel_count: u32) -> Self {
        self.channel_count = channel_count;
        self
    }
    /// Sets sample rate in Hz.
    pub const fn sample_rate(mut self, sample_rate: u32) -> Self {
        self.sample_rate = sample_rate;
        self
    }
    /// Sets bits per sample.
    pub const fn bit_per_sample(mut self, bit_per_sample: u32) -> Self {
        self.bit_per_sample = bit_per_sample;
        self
    }
    /// Sets audio codec/subtype (e.g., [`AudioSettingsSubType::AAC`]).
    pub const fn sub_type(mut self, sub_type: AudioSettingsSubType) -> Self {
        self.sub_type = sub_type;
        self
    }
    /// Disables or enables audio encoding.
    pub const fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    fn build(self) -> Result<(AudioEncodingProperties, bool), VideoEncoderError> {
        let properties = AudioEncodingProperties::new()?;
        properties.SetBitrate(self.bitrate)?;
        properties.SetChannelCount(self.channel_count)?;
        properties.SetSampleRate(self.sample_rate)?;
        properties.SetBitsPerSample(self.bit_per_sample)?;
        properties.SetSubtype(&self.sub_type.to_hstring())?;
        Ok((properties, self.disabled))
    }
}

impl Default for AudioSettingsBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Builder for configuring container settings.
pub struct ContainerSettingsBuilder {
    sub_type: ContainerSettingsSubType,
}
impl ContainerSettingsBuilder {
    /// Constructs a new [`ContainerSettingsBuilder`].
    ///
    /// Default subtype: [`ContainerSettingsSubType::MPEG4`].
    pub const fn new() -> Self {
        Self { sub_type: ContainerSettingsSubType::MPEG4 }
    }
    /// Sets the container subtype (e.g., [`ContainerSettingsSubType::MPEG4`]).
    pub const fn sub_type(mut self, sub_type: ContainerSettingsSubType) -> Self {
        self.sub_type = sub_type;
        self
    }
    fn build(self) -> Result<ContainerEncodingProperties, VideoEncoderError> {
        let properties = ContainerEncodingProperties::new()?;
        properties.SetSubtype(&self.sub_type.to_hstring())?;
        Ok(properties)
    }
}
impl Default for ContainerSettingsBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Video encoder subtypes.
#[derive(Eq, PartialEq, Clone, Copy, Debug)]
pub enum VideoSettingsSubType {
    /// Uncompressed 32-bit ARGB (8:8:8:8).
    ARGB32,
    /// Uncompressed 32-bit BGRA (8:8:8:8).
    BGRA8,
    /// 16-bit depth format.
    D16,
    /// H.263 video.
    H263,
    /// H.264/AVC video.
    H264,
    /// H.264 elementary stream.
    H264ES,
    /// H.265/HEVC video.
    HEVC,
    /// H.265/HEVC elementary stream.
    HEVCES,
    /// Planar YUV 4:2:0 (IYUV).
    IYUV,
    /// 8-bit luminance (grayscale).
    L8,
    /// 16-bit luminance (grayscale).
    L16,
    /// Motion JPEG.
    MJPG,
    /// NV12 YUV 4:2:0 (semi-planar).
    NV12,
    /// MPEG-1 video.
    MPEG1,
    /// MPEG-2 video.
    MPEG2,
    /// 24-bit RGB.
    RGB24,
    /// 32-bit RGB.
    RGB32,
    /// Windows Media Video 9 (WMV3).
    WMV3,
    /// Windows Media Video Advanced Profile (VC-1).
    WVC1,
    /// VP9 video.
    VP9,
    /// Packed YUY2 4:2:2.
    YUY2,
    /// Planar YV12 4:2:0.
    YV12,
}
impl VideoSettingsSubType {
    /// Returns the Windows Media subtype identifier string for this [`VideoSettingsSubType`].
    pub fn to_hstring(&self) -> HSTRING {
        let s = match self {
            Self::ARGB32 => "ARGB32",
            Self::BGRA8 => "BGRA8",
            Self::D16 => "D16",
            Self::H263 => "H263",
            Self::H264 => "H264",
            Self::H264ES => "H264ES",
            Self::HEVC => "HEVC",
            Self::HEVCES => "HEVCES",
            Self::IYUV => "IYUV",
            Self::L8 => "L8",
            Self::L16 => "L16",
            Self::MJPG => "MJPG",
            Self::NV12 => "NV12",
            Self::MPEG1 => "MPEG1",
            Self::MPEG2 => "MPEG2",
            Self::RGB24 => "RGB24",
            Self::RGB32 => "RGB32",
            Self::WMV3 => "WMV3",
            Self::WVC1 => "WVC1",
            Self::VP9 => "VP9",
            Self::YUY2 => "YUY2",
            Self::YV12 => "YV12",
        };
        HSTRING::from(s)
    }
}

/// Audio encoder subtypes.
#[derive(Eq, PartialEq, Clone, Copy, Debug)]
pub enum AudioSettingsSubType {
    /// Advanced Audio Coding (AAC).
    AAC,
    /// Dolby Digital (AC-3).
    AC3,
    /// AAC framed with ADTS headers.
    AACADTS,
    /// AAC with HDCP protection.
    AACHDCP,
    /// AC-3 over S/PDIF.
    AC3SPDIF,
    /// AC-3 with HDCP protection.
    AC3HDCP,
    /// ADTS (Audio Data Transport Stream).
    ADTS,
    /// Apple Lossless Audio Codec (ALAC).
    ALAC,
    /// Adaptive Multi-Rate Narrowband (AMR-NB).
    AMRNB,
    /// Adaptive Multi-Rate Wideband (AMR-WB).
    AWRWB,
    /// DTS audio.
    DTS,
    /// Enhanced AC-3 (E-AC-3).
    EAC3,
    /// Free Lossless Audio Codec (FLAC).
    FLAC,
    /// 32-bit floating-point PCM.
    Float,
    /// MPEG-1/2 Layer III (MP3).
    MP3,
    /// Generic MPEG audio.
    MPEG,
    /// Opus audio.
    OPUS,
    /// Pulse-code modulation (PCM).
    PCM,
    /// Windows Media Audio 8.
    WMA8,
    /// Windows Media Audio 9.
    WMA9,
    /// Vorbis audio.
    Vorbis,
}
impl AudioSettingsSubType {
    /// Returns the Windows Media subtype identifier string for this [`AudioSettingsSubType`].
    pub fn to_hstring(&self) -> HSTRING {
        let s = match self {
            Self::AAC => "AAC",
            Self::AC3 => "AC3",
            Self::AACADTS => "AACADTS",
            Self::AACHDCP => "AACHDCP",
            Self::AC3SPDIF => "AC3SPDIF",
            Self::AC3HDCP => "AC3HDCP",
            Self::ADTS => "ADTS",
            Self::ALAC => "ALAC",
            Self::AMRNB => "AMRNB",
            Self::AWRWB => "AWRWB",
            Self::DTS => "DTS",
            Self::EAC3 => "EAC3",
            Self::FLAC => "FLAC",
            Self::Float => "Float",
            Self::MP3 => "MP3",
            Self::MPEG => "MPEG",
            Self::OPUS => "OPUS",
            Self::PCM => "PCM",
            Self::WMA8 => "WMA8",
            Self::WMA9 => "WMA9",
            Self::Vorbis => "Vorbis",
        };
        HSTRING::from(s)
    }
}

/// Container subtypes.
#[derive(Eq, PartialEq, Clone, Copy, Debug)]
pub enum ContainerSettingsSubType {
    /// Advanced Systems Format (ASF).
    ASF,
    /// Raw MP3 container.
    MP3,
    /// MPEG-4 container (e.g., MP4).
    MPEG4,
    /// Audio Video Interleave (AVI).
    AVI,
    /// MPEG-2 container.
    MPEG2,
    /// WAVE (WAV) container.
    WAVE,
    /// AAC ADTS stream.
    AACADTS,
    /// ADTS container.
    ADTS,
    /// 3GP container.
    GP3,
    /// AMR container.
    AMR,
    /// FLAC container.
    FLAC,
}
impl ContainerSettingsSubType {
    /// Returns the Windows Media container subtype identifier string for this
    /// [`ContainerSettingsSubType`].
    pub fn to_hstring(&self) -> HSTRING {
        match self {
            Self::ASF => HSTRING::from("ASF"),
            Self::MP3 => HSTRING::from("MP3"),
            Self::MPEG4 => HSTRING::from("MPEG4"),
            Self::AVI => HSTRING::from("AVI"),
            Self::MPEG2 => HSTRING::from("MPEG2"),
            Self::WAVE => HSTRING::from("WAVE"),
            Self::AACADTS => HSTRING::from("AACADTS"),
            Self::ADTS => HSTRING::from("ADTS"),
            Self::GP3 => HSTRING::from("3GP"),
            Self::AMR => HSTRING::from("AMR"),
            Self::FLAC => HSTRING::from("FLAC"),
        }
    }
}

/// Encodes video frames (and optional audio) and writes them to a file or stream.
///
/// Frames are provided as Direct3D surfaces or raw BGRA buffers. Audio can be pushed
/// as interleaved PCM bytes.
///
/// - Use [`VideoEncoder::new`] for file output or [`VideoEncoder::new_from_stream`] for stream
///   output.
/// - Push frames with [`VideoEncoder::send_frame`] or [`VideoEncoder::send_frame_buffer`].
/// - Optionally push audio with [`VideoEncoder::send_audio_buffer`] or use
///   [`VideoEncoder::send_frame_with_audio`].
/// - Call [`VideoEncoder::finish`] to finalize the container.
///
/// # Example
/// ```no_run
/// use windows_capture::encoder::{
///     AudioSettingsBuilder, ContainerSettingsBuilder, VideoEncoder, VideoSettingsBuilder,
/// };
///
/// // Create an encoder that outputs H.265 in an MP4 container
/// let mut encoder = VideoEncoder::new(
///     VideoSettingsBuilder::new(1920, 1080),
///     AudioSettingsBuilder::new().disabled(true),
///     ContainerSettingsBuilder::new(),
///     "capture.mp4",
/// )
/// .unwrap();
///
/// // In your capture loop, push frames:
/// // encoder.send_frame(&frame).unwrap();
///
/// // When done:
/// // encoder.finish().unwrap();
/// ```
pub struct VideoEncoder {
    // Video timing
    origin_timestamp: Option<i64>,
    last_video_timestamp: Option<i64>,

    // Bounded sample queues
    video_queue: Arc<VideoQueue>,
    audio_queue: Arc<AudioQueue>,
    audio_sender: AudioSender,
    counters: Arc<EncoderCounters>,

    // MSS event tokens
    sample_requested: i64,
    media_stream_source: MediaStreamSource,
    starting: i64,

    // Transcode worker
    transcode_thread: Option<JoinHandle<()>>,
    transcode_result: Arc<Mutex<Option<Result<(), String>>>>,
    transcode_done: Arc<(Mutex<bool>, Condvar)>,
    error_notify: Arc<AtomicBool>,
    stream_error: Arc<Mutex<Option<String>>>,
    stream_error_notify: Arc<AtomicBool>,
    abandoned: Arc<AtomicBool>,

    // Feature toggles
    is_video_disabled: bool,
    is_audio_disabled: bool,

    // Video sizing constraints
    target_width: u32,
    target_height: u32,
    target_color_format: ColorFormat,

    cached_surface: Option<CachedSurface>,
}

impl VideoEncoder {
    fn create_cached_surface(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        format: ColorFormat,
    ) -> Result<CachedSurface, VideoEncoderError> {
        let texture_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT(format as i32),
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };

        let mut texture = None;
        unsafe {
            device.CreateTexture2D(&texture_desc, None, Some(&mut texture))?;
        }
        let texture = texture.expect("CreateTexture2D returned None");

        let mut render_target = None;
        unsafe {
            device.CreateRenderTargetView(&texture, None, Some(&mut render_target))?;
        }
        let render_target_view = render_target.map(SendDirectX::new);

        let dxgi_surface: IDXGISurface = texture.cast()?;
        let inspectable = unsafe { CreateDirect3D11SurfaceFromDXGISurface(&dxgi_surface)? };
        let surface: IDirect3DSurface = inspectable.cast()?;

        Ok(CachedSurface {
            width,
            height,
            format,
            texture: SendDirectX::new(texture),
            surface: SendDirectX::new(surface),
            render_target_view,
        })
    }

    fn record_stream_error(
        slot: &Mutex<Option<String>>,
        notify: &AtomicBool,
        message: String,
    ) {
        let mut guard = slot.lock();
        if guard.is_none() {
            *guard = Some(message);
        }
        drop(guard);
        notify.store(true, atomic::Ordering::Relaxed);
    }

    fn attach_sample_requested_handlers(
        media_stream_source: &MediaStreamSource,
        is_video_disabled: bool,
        is_audio_disabled: bool,
        video: Arc<VideoConsumer>,
        audio: Arc<AudioConsumer>,
        audio_block_align: u32,
        audio_sample_rate: u32,
        stream_error: Arc<Mutex<Option<String>>>,
        stream_error_notify: Arc<AtomicBool>,
    ) -> Result<i64, VideoEncoderError> {
        let token = media_stream_source.SampleRequested(&TypedEventHandler::<
            MediaStreamSource,
            MediaStreamSourceSampleRequestedEventArgs,
        >::new(move |_, sample_requested| {
            let sample_requested = sample_requested
                .as_ref()
                .expect("MediaStreamSource SampleRequested parameter was None. This should not happen.");

            let request = sample_requested.Request()?;
            let is_audio = request.StreamDescriptor()?.cast::<AudioStreamDescriptor>().is_ok();

            // Always offload blocking work to the thread pool; never block the MSS event
            // thread. The RAII guard guarantees the deferral completes on every path.
            let deferral = DeferralGuard::new(request.GetDeferral()?);

            if is_audio {
                audio.counters.audio_events.fetch_add(1, Ordering::Relaxed);
                if is_audio_disabled {
                    let _ = request.SetSample(None);
                    deferral.complete();
                } else {
                    let request_clone = request;
                    let audio = audio.clone();
                    let stream_error = stream_error.clone();
                    let stream_error_notify = stream_error_notify.clone();
                    ThreadPool::RunWithPriorityAndOptionsAsync(
                        &WorkItemHandler::new(move |_| {
                            let in_flight = audio.counters.audio_in_flight.fetch_add(1, Ordering::Relaxed) + 1;
                            audio.counters.audio_in_flight_max.fetch_max(in_flight, Ordering::Relaxed);
                            let outcome: windows::core::Result<()> = (|| {
                                let _guard = audio.request_lock.lock();
                                match audio.queue.pop_blocking() {
                                    Some((bytes, timestamp)) => {
                                        let buf = CryptographicBuffer::CreateFromByteArray(&bytes)?;
                                        let sample = MediaStreamSample::CreateFromBuffer(&buf, timestamp)?;
                                        // Duration = (frames / sample_rate) in 100ns ticks
                                        // frames = bytes / block_align
                                        let frames = (bytes.len() as u32) / audio_block_align;
                                        let duration_ticks =
                                            (frames as i64) * 10_000_000i64 / (audio_sample_rate as i64);
                                        sample.SetDuration(TimeSpan { Duration: duration_ticks })?;
                                        request_clone.SetSample(&sample)?;
                                        audio.counters.audio_chunks_sent.fetch_add(1, Ordering::Relaxed);
                                    }
                                    None => {
                                        request_clone.SetSample(None)?;
                                    }
                                }
                                Ok(())
                            })();
                            if let Err(err) = &outcome {
                                let _ = request_clone.SetSample(None);
                                Self::record_stream_error(
                                    &stream_error,
                                    &stream_error_notify,
                                    format!("audio sample delivery failed: {err}"),
                                );
                            }
                            deferral.complete();
                            audio.counters.audio_in_flight.fetch_sub(1, Ordering::Relaxed);
                            outcome
                        }),
                        WorkItemPriority::Normal,
                        WorkItemOptions::None,
                    )?;
                }
            } else if is_video_disabled {
                let _ = request.SetSample(None);
                deferral.complete();
            } else {
                video.counters.video_events.fetch_add(1, Ordering::Relaxed);
                let request_clone = request;
                let video = video.clone();
                let stream_error = stream_error.clone();
                let stream_error_notify = stream_error_notify.clone();
                ThreadPool::RunWithPriorityAndOptionsAsync(
                    &WorkItemHandler::new(move |_| {
                        video.counters.video_requests.fetch_add(1, Ordering::Relaxed);
                        let in_flight = video.counters.video_in_flight.fetch_add(1, Ordering::Relaxed) + 1;
                        video.counters.video_in_flight_max.fetch_max(in_flight, Ordering::Relaxed);
                        let outcome: windows::core::Result<()> = (|| {
                            let _guard = video.request_lock.lock();
                            match video.queue.pop_blocking() {
                                Some(frame) => {
                                    let QueuedVideo { payload, timestamp, release, recycler } = frame;
                                    let sample = match payload {
                                        VideoPayload::Surface(surface) => {
                                            let sample = MediaStreamSample::CreateFromDirect3D11Surface(
                                                &surface.0,
                                                timestamp,
                                            )?;
                                            drop(surface);
                                            sample
                                        }
                                        VideoPayload::Buffer(bytes) => {
                                            let buf = CryptographicBuffer::CreateFromByteArray(&bytes)?;
                                            if let Some(recycler) = recycler {
                                                recycler(bytes);
                                            }
                                            MediaStreamSample::CreateFromBuffer(&buf, timestamp)?
                                        }
                                    };
                                    request_clone.SetSample(&sample)?;
                                    drop(release);
                                    video.counters.encoded_frames.fetch_add(1, Ordering::Relaxed);
                                }
                                None => {
                                    request_clone.SetSample(None)?;
                                }
                            }
                            Ok(())
                        })();
                        if let Err(err) = &outcome {
                            let _ = request_clone.SetSample(None);
                            Self::record_stream_error(
                                &stream_error,
                                &stream_error_notify,
                                format!("video sample delivery failed: {err}"),
                            );
                        }
                        deferral.complete();
                        video.counters.video_in_flight.fetch_sub(1, Ordering::Relaxed);
                        outcome
                    }),
                    WorkItemPriority::Normal,
                    WorkItemOptions::None,
                )?;
            }

            Ok(())
        }))?;
        Ok(token)
    }

    /// Constructs a new `VideoEncoder` that writes to a file path.
    #[inline]
    pub fn new<P: AsRef<Path>>(
        video_settings: VideoSettingsBuilder,
        audio_settings: AudioSettingsBuilder,
        container_settings: ContainerSettingsBuilder,
        path: P,
    ) -> Result<Self, VideoEncoderError> {
        let path = path.as_ref();
        let cleanup_path = path.to_path_buf();
        let media_encoding_profile = MediaEncodingProfile::new()?;

        let (video_encoding_properties_cfg, is_video_disabled) = video_settings.build()?;
        media_encoding_profile.SetVideo(&video_encoding_properties_cfg)?;
        let (audio_encoding_properties_cfg, is_audio_disabled) = audio_settings.build()?;
        if !is_audio_disabled {
            media_encoding_profile.SetAudio(&audio_encoding_properties_cfg)?;
        }
        let container_encoding_properties = container_settings.build()?;
        media_encoding_profile.SetContainer(&container_encoding_properties)?;

        let target_width = video_encoding_properties_cfg.Width()?;
        let target_height = video_encoding_properties_cfg.Height()?;
        let target_color_format = ColorFormat::Bgra8;

        let video_encoding_properties = VideoEncodingProperties::CreateUncompressed(
            &MediaEncodingSubtypes::Bgra8()?,
            video_encoding_properties_cfg.Width()?,
            video_encoding_properties_cfg.Height()?,
        )?;
        let video_stream_descriptor = VideoStreamDescriptor::Create(&video_encoding_properties)?;

        // Stream descriptor uses PCM; the profile still encodes to AAC/OPUS/etc.
        let audio_desc_props = AudioEncodingProperties::CreatePcm(
            audio_encoding_properties_cfg.SampleRate()?,
            audio_encoding_properties_cfg.ChannelCount()?,
            audio_encoding_properties_cfg.BitsPerSample()?,
        )?;
        let audio_stream_descriptor = AudioStreamDescriptor::Create(&audio_desc_props)?;

        // Compute audio block align/sample-rate for monotonic clock
        let audio_sr = audio_desc_props.SampleRate()?;
        let audio_ch = audio_desc_props.ChannelCount()?;
        let audio_bps = audio_desc_props.BitsPerSample()?;
        let audio_block_align = (audio_bps / 8) * audio_ch;

        let media_stream_source = if is_audio_disabled {
            MediaStreamSource::CreateFromDescriptors(&video_stream_descriptor, None::<&IMediaStreamDescriptor>)?
        } else {
            MediaStreamSource::CreateFromDescriptors(&video_stream_descriptor, &audio_stream_descriptor)?
        };
        // A non-zero buffer time makes the pipeline stall video SampleRequested in long bursts
        // whenever the audio stream is enabled; 0 keeps video requests flowing at capture rate.
        media_stream_source.SetBufferTime(Duration::from_millis(0).into())?;

        let starting = media_stream_source.Starting(&TypedEventHandler::<
            MediaStreamSource,
            MediaStreamSourceStartingEventArgs,
        >::new(move |_, stream_start| {
            let stream_start =
                stream_start.as_ref().expect("MediaStreamSource Starting parameter was None. This should not happen.");
            stream_start.Request()?.SetActualStartPosition(TimeSpan { Duration: 0 })?;
            Ok(())
        }))?;

        let counters = Arc::new(EncoderCounters::default());
        let frame_bytes = u64::from(target_width) * u64::from(target_height) * 4;
        let video_capacity = if frame_bytes > VIDEO_FRAME_LARGE_BYTES {
            VIDEO_QUEUE_CAPACITY_LARGE
        } else {
            VIDEO_QUEUE_CAPACITY_SMALL
        };
        let video_queue = Arc::new(VideoQueue::new(video_capacity, counters.clone()));
        let audio_queue = Arc::new(AudioQueue::new(counters.clone()));
        let video_consumer = Arc::new(VideoConsumer {
            queue: video_queue.clone(),
            request_lock: Mutex::new(()),
            counters: counters.clone(),
        });
        let audio_consumer = Arc::new(AudioConsumer {
            queue: audio_queue.clone(),
            request_lock: Mutex::new(()),
            counters: counters.clone(),
        });
        let audio_sender = AudioSender {
            queue: audio_queue.clone(),
            audio_block_align,
            audio_sample_rate: audio_sr,
            samples_sent: Arc::new(AtomicU64::new(0)),
        };

        let stream_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let stream_error_notify = Arc::new(AtomicBool::new(false));
        let sample_requested = Self::attach_sample_requested_handlers(
            &media_stream_source,
            is_video_disabled,
            is_audio_disabled,
            video_consumer,
            audio_consumer,
            audio_block_align,
            audio_sr,
            stream_error.clone(),
            stream_error_notify.clone(),
        )?;

        let media_transcoder = MediaTranscoder::new()?;
        media_transcoder.SetHardwareAccelerationEnabled(true)?;

        File::create(path)?;
        let path = fs::canonicalize(path)?.to_string_lossy()[4..].to_string();
        let path = Path::new(&path);
        let path = &HSTRING::from(path.as_os_str().to_os_string());

        let file = StorageFile::GetFileFromPathAsync(path)?.join()?;
        let media_stream_output = file.OpenAsync(FileAccessMode::ReadWrite)?.join()?;

        let transcode = media_transcoder
            .PrepareMediaStreamSourceTranscodeAsync(
                &media_stream_source,
                &media_stream_output,
                &media_encoding_profile,
            )?
            .join()?;

        let error_notify = Arc::new(AtomicBool::new(false));
        let abandoned = Arc::new(AtomicBool::new(false));
        let transcode_result: Arc<Mutex<Option<Result<(), String>>>> = Arc::new(Mutex::new(None));
        let transcode_done: Arc<(Mutex<bool>, Condvar)> = Arc::new((Mutex::new(false), Condvar::new()));
        let transcode_thread = thread::spawn({
            let error_notify = error_notify.clone();
            let abandoned = abandoned.clone();
            let cleanup_path = cleanup_path.clone();
            let transcode_result = transcode_result.clone();
            let transcode_done = transcode_done.clone();
            move || {
                let outcome = (|| -> windows::core::Result<()> {
                    let operation = transcode.TranscodeAsync()?;
                    operation.join()?;
                    Ok(())
                })();
                match &outcome {
                    Ok(()) => {
                        *transcode_result.lock() = Some(Ok(()));
                    }
                    Err(err) => {
                        error_notify.store(true, atomic::Ordering::Relaxed);
                        *transcode_result.lock() = Some(Err(err.to_string()));
                    }
                }
                drop(transcode);
                drop(media_transcoder);
                if abandoned.load(atomic::Ordering::Relaxed) {
                    let _ = fs::remove_file(&cleanup_path);
                }
                {
                    let (lock, cv) = &*transcode_done;
                    *lock.lock() = true;
                    cv.notify_all();
                }
            }
        });

        Ok(Self {
            origin_timestamp: None,
            last_video_timestamp: None,
            video_queue,
            audio_queue,
            audio_sender,
            counters,
            sample_requested,
            media_stream_source,
            starting,
            transcode_thread: Some(transcode_thread),
            transcode_result,
            transcode_done,
            error_notify,
            stream_error,
            stream_error_notify,
            abandoned,
            is_video_disabled,
            is_audio_disabled,
            target_width,
            target_height,
            target_color_format,
            cached_surface: None,
        })
    }

    /// Constructs a new `VideoEncoder` that writes to the given stream.
    ///
    /// Unlike [`VideoEncoder::new`], which writes directly to a file, this constructor writes
    /// encoded output into any [`IRandomAccessStream`]. Use [`InMemoryRandomAccessStream`] to
    /// keep the encoded video in memory (e.g., for network streaming or further processing).
    ///
    /// # Example
    /// ```no_run
    /// use windows::Storage::Streams::InMemoryRandomAccessStream;
    /// use windows::core::Interface;
    /// use windows_capture::encoder::{
    ///     AudioSettingsBuilder, ContainerSettingsBuilder, VideoEncoder, VideoSettingsBuilder,
    /// };
    ///
    /// let stream = InMemoryRandomAccessStream::new().unwrap();
    ///
    /// let encoder = VideoEncoder::new_from_stream(
    ///     VideoSettingsBuilder::new(1920, 1080),
    ///     AudioSettingsBuilder::new().disabled(true),
    ///     ContainerSettingsBuilder::new(),
    ///     stream.cast().unwrap(),
    /// )
    /// .unwrap();
    /// ```
    #[inline]
    pub fn new_from_stream(
        video_settings: VideoSettingsBuilder,
        audio_settings: AudioSettingsBuilder,
        container_settings: ContainerSettingsBuilder,
        stream: IRandomAccessStream,
    ) -> Result<Self, VideoEncoderError> {
        let media_encoding_profile = MediaEncodingProfile::new()?;

        let (video_encoding_properties_cfg, is_video_disabled) = video_settings.build()?;
        media_encoding_profile.SetVideo(&video_encoding_properties_cfg)?;
        let (audio_encoding_properties_cfg, is_audio_disabled) = audio_settings.build()?;
        if !is_audio_disabled {
            media_encoding_profile.SetAudio(&audio_encoding_properties_cfg)?;
        }
        let container_encoding_properties = container_settings.build()?;
        media_encoding_profile.SetContainer(&container_encoding_properties)?;

        let target_width = video_encoding_properties_cfg.Width()?;
        let target_height = video_encoding_properties_cfg.Height()?;
        let target_color_format = ColorFormat::Bgra8;

        let video_encoding_properties = VideoEncodingProperties::CreateUncompressed(
            &MediaEncodingSubtypes::Bgra8()?,
            video_encoding_properties_cfg.Width()?,
            video_encoding_properties_cfg.Height()?,
        )?;
        let video_stream_descriptor = VideoStreamDescriptor::Create(&video_encoding_properties)?;

        let audio_desc_props = AudioEncodingProperties::CreatePcm(
            audio_encoding_properties_cfg.SampleRate()?,
            audio_encoding_properties_cfg.ChannelCount()?,
            audio_encoding_properties_cfg.BitsPerSample()?,
        )?;
        let audio_stream_descriptor = AudioStreamDescriptor::Create(&audio_desc_props)?;

        // Monotonic audio timing parameters
        let audio_sr = audio_desc_props.SampleRate()?;
        let audio_ch = audio_desc_props.ChannelCount()?;
        let audio_bps = audio_desc_props.BitsPerSample()?;
        let audio_block_align = (audio_bps / 8) * audio_ch;

        let media_stream_source = if is_audio_disabled {
            MediaStreamSource::CreateFromDescriptors(&video_stream_descriptor, None::<&IMediaStreamDescriptor>)?
        } else {
            MediaStreamSource::CreateFromDescriptors(&video_stream_descriptor, &audio_stream_descriptor)?
        };
        media_stream_source.SetBufferTime(Duration::from_millis(0).into())?;

        let starting = media_stream_source.Starting(&TypedEventHandler::<
            MediaStreamSource,
            MediaStreamSourceStartingEventArgs,
        >::new(move |_, stream_start| {
            let stream_start =
                stream_start.as_ref().expect("MediaStreamSource Starting parameter was None. This should not happen.");
            stream_start.Request()?.SetActualStartPosition(TimeSpan { Duration: 0 })?;
            Ok(())
        }))?;

        let counters = Arc::new(EncoderCounters::default());
        let frame_bytes = u64::from(target_width) * u64::from(target_height) * 4;
        let video_capacity = if frame_bytes > VIDEO_FRAME_LARGE_BYTES {
            VIDEO_QUEUE_CAPACITY_LARGE
        } else {
            VIDEO_QUEUE_CAPACITY_SMALL
        };
        let video_queue = Arc::new(VideoQueue::new(video_capacity, counters.clone()));
        let audio_queue = Arc::new(AudioQueue::new(counters.clone()));
        let video_consumer = Arc::new(VideoConsumer {
            queue: video_queue.clone(),
            request_lock: Mutex::new(()),
            counters: counters.clone(),
        });
        let audio_consumer = Arc::new(AudioConsumer {
            queue: audio_queue.clone(),
            request_lock: Mutex::new(()),
            counters: counters.clone(),
        });
        let audio_sender = AudioSender {
            queue: audio_queue.clone(),
            audio_block_align,
            audio_sample_rate: audio_sr,
            samples_sent: Arc::new(AtomicU64::new(0)),
        };

        let stream_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let stream_error_notify = Arc::new(AtomicBool::new(false));
        let sample_requested = Self::attach_sample_requested_handlers(
            &media_stream_source,
            is_video_disabled,
            is_audio_disabled,
            video_consumer,
            audio_consumer,
            audio_block_align,
            audio_sr,
            stream_error.clone(),
            stream_error_notify.clone(),
        )?;

        let media_transcoder = MediaTranscoder::new()?;
        media_transcoder.SetHardwareAccelerationEnabled(true)?;

        let transcode = media_transcoder
            .PrepareMediaStreamSourceTranscodeAsync(&media_stream_source, &stream, &media_encoding_profile)?
            .join()?;

        let error_notify = Arc::new(AtomicBool::new(false));
        let abandoned = Arc::new(AtomicBool::new(false));
        let transcode_result: Arc<Mutex<Option<Result<(), String>>>> = Arc::new(Mutex::new(None));
        let transcode_done: Arc<(Mutex<bool>, Condvar)> = Arc::new((Mutex::new(false), Condvar::new()));
        let transcode_thread = thread::spawn({
            let error_notify = error_notify.clone();
            let transcode_result = transcode_result.clone();
            let transcode_done = transcode_done.clone();
            move || {
                let outcome = (|| -> windows::core::Result<()> {
                    let operation = transcode.TranscodeAsync()?;
                    operation.join()?;
                    Ok(())
                })();
                match &outcome {
                    Ok(()) => {
                        *transcode_result.lock() = Some(Ok(()));
                    }
                    Err(err) => {
                        error_notify.store(true, atomic::Ordering::Relaxed);
                        *transcode_result.lock() = Some(Err(err.to_string()));
                    }
                }
                drop(transcode);
                drop(media_transcoder);
                {
                    let (lock, cv) = &*transcode_done;
                    *lock.lock() = true;
                    cv.notify_all();
                }
            }
        });

        Ok(Self {
            origin_timestamp: None,
            last_video_timestamp: None,
            video_queue,
            audio_queue,
            audio_sender,
            counters,
            sample_requested,
            media_stream_source,
            starting,
            transcode_thread: Some(transcode_thread),
            transcode_result,
            transcode_done,
            error_notify,
            stream_error,
            stream_error_notify,
            abandoned,
            is_video_disabled,
            is_audio_disabled,
            target_width,
            target_height,
            target_color_format,
            cached_surface: None,
        })
    }

    fn build_padded_surface(&mut self, frame: &Frame) -> Result<SendDirectX<IDirect3DSurface>, VideoEncoderError> {
        let frame_format = frame.color_format();
        let needs_recreate = self.cached_surface.as_ref().is_none_or(|cache| {
            cache.format != frame_format || cache.width != self.target_width || cache.height != self.target_height
        });

        if needs_recreate {
            let surface =
                Self::create_cached_surface(frame.device(), self.target_width, self.target_height, frame_format)?;
            self.cached_surface = Some(surface);
            self.target_color_format = frame_format;
        }

        let cache = self.cached_surface.as_mut().expect("cached_surface must be populated before use");
        let context = frame.device_context();

        if let Some(rtv) = &cache.render_target_view {
            let clear_color = [0.0f32, 0.0, 0.0, 1.0];
            unsafe {
                context.ClearRenderTargetView(&rtv.0, &clear_color);
            }
        }

        let copy_width = self.target_width.min(frame.width());
        let copy_height = self.target_height.min(frame.height());

        if copy_width > 0 && copy_height > 0 {
            let source_box = D3D11_BOX { left: 0, top: 0, front: 0, right: copy_width, bottom: copy_height, back: 1 };
            unsafe {
                context.CopySubresourceRegion(
                    &cache.texture.0,
                    0,
                    0,
                    0,
                    0,
                    frame.as_raw_texture(),
                    0,
                    Some(&source_box),
                );
            }
        }

        unsafe {
            context.Flush();
        }

        Ok(SendDirectX::new(cache.surface.0.clone()))
    }

    /// Returns the shared runtime counters for this encoder.
    #[must_use]
    pub fn counters(&self) -> Arc<EncoderCounters> {
        self.counters.clone()
    }

    /// Returns a cloneable handle that pushes audio chunks into this encoder's bounded audio queue.
    #[must_use]
    pub fn audio_sender(&self) -> AudioSender {
        self.audio_sender.clone()
    }

    /// Anchors the video timeline at `origin` (in the same 100 ns units as the timestamps passed
    /// to the send methods). If never called, the first pushed frame's timestamp is used.
    pub fn set_timestamp_origin(&mut self, origin: i64) {
        if self.origin_timestamp.is_none() {
            self.origin_timestamp = Some(origin);
        }
    }

    fn video_timestamp(&mut self, timestamp: i64) -> TimeSpan {
        let origin = match self.origin_timestamp {
            Some(origin) => origin,
            None => {
                self.origin_timestamp = Some(timestamp);
                timestamp
            }
        };
        let mut shifted = timestamp.saturating_sub(origin).max(0);
        if let Some(last) = self.last_video_timestamp
            && shifted <= last
        {
            shifted = last.saturating_add(1);
        }
        self.last_video_timestamp = Some(shifted);
        TimeSpan { Duration: shifted }
    }

    fn transcode_failure(&self) -> VideoEncoderError {
        let message = self
            .transcode_result
            .lock()
            .clone()
            .and_then(|result| result.err())
            .unwrap_or_else(|| "Transcode failed".to_string());
        VideoEncoderError::TranscodeFailed(message)
    }

    fn check_transcode_error(&mut self) -> Result<(), VideoEncoderError> {
        if self.stream_error_notify.load(atomic::Ordering::Relaxed) {
            let message = self
                .stream_error
                .lock()
                .clone()
                .unwrap_or_else(|| "Sample delivery failed".to_string());
            return Err(VideoEncoderError::TranscodeFailed(message));
        }
        if self.error_notify.load(atomic::Ordering::Relaxed) {
            if let Some(thread) = self.transcode_thread.take() {
                let _ = thread.join();
            }
            return Err(self.transcode_failure());
        }
        Ok(())
    }

    fn wait_for_transcode(&mut self, timeout: Duration) -> bool {
        let (lock, cv) = &*self.transcode_done;
        let mut done = lock.lock();
        if !*done {
            let _ = cv.wait_for(&mut done, timeout);
        }
        let finished = *done;
        drop(done);
        if finished && let Some(thread) = self.transcode_thread.take() {
            let _ = thread.join();
        }
        finished
    }

    /// Queues a pooled Direct3D surface sample without blocking.
    ///
    /// The surface lease is returned once the media sample has been handed to the stream source;
    /// the surface pool probes COM references before reusing a slot, so the texture is never
    /// overwritten while the transcoder still references it. When the queue is full the oldest
    /// queued frame is dropped.
    ///
    /// # Errors
    ///
    /// Returns [`VideoEncoderError::VideoDisabled`] when video is disabled, or a transcode error.
    pub fn try_send_surface(&mut self, lease: SurfaceLease, timestamp: i64) -> Result<(), VideoEncoderError> {
        if self.is_video_disabled {
            return Err(VideoEncoderError::VideoDisabled);
        }
        let timestamp = self.video_timestamp(timestamp);
        let surface = SendDirectX::new(lease.surface().clone());
        let release = ReleaseToken::new(Box::new(move || drop(lease)));
        self.video_queue.push(QueuedVideo {
            payload: VideoPayload::Surface(surface),
            timestamp,
            release: Some(release),
            recycler: None,
        });
        self.check_transcode_error()
    }

    /// Queues an owned raw BGRA buffer without blocking. When the encoder has copied the bytes
    /// into a media sample (or drops the frame) the buffer's recycle callback is invoked.
    ///
    /// # Errors
    ///
    /// Returns [`VideoEncoderError::VideoDisabled`] when video is disabled, or a transcode error.
    pub fn try_send_buffer_owned(&mut self, buffer: RecycledBuffer, timestamp: i64) -> Result<(), VideoEncoderError> {
        if self.is_video_disabled {
            return Err(VideoEncoderError::VideoDisabled);
        }
        let timestamp = self.video_timestamp(timestamp);
        let RecycledBuffer { bytes, recycle } = buffer;
        self.video_queue.push(QueuedVideo {
            payload: VideoPayload::Buffer(bytes),
            timestamp,
            release: None,
            recycler: recycle,
        });
        self.check_transcode_error()
    }

    /// Sends a video frame (DirectX). Returns immediately.
    #[inline]
    pub fn send_frame(&mut self, frame: &Frame) -> Result<(), VideoEncoderError> {
        if self.is_video_disabled {
            return Err(VideoEncoderError::VideoDisabled);
        }

        let raw = frame.timestamp()?.Duration;
        let timestamp = self.video_timestamp(raw);

        let surface = if frame.width() == self.target_width && frame.height() == self.target_height {
            SendDirectX::new(frame.as_raw_surface().clone())
        } else {
            self.build_padded_surface(frame)?
        };

        self.video_queue.push(QueuedVideo {
            payload: VideoPayload::Surface(surface),
            timestamp,
            release: None,
            recycler: None,
        });

        self.check_transcode_error()
    }

    /// Sends a video frame and an audio buffer (owned). Returns immediately.
    /// Audio timestamp is derived from total samples sent so far (monotonic).
    #[inline]
    pub fn send_frame_with_audio(&mut self, frame: &mut Frame, audio_buffer: &[u8]) -> Result<(), VideoEncoderError> {
        if self.is_video_disabled {
            return Err(VideoEncoderError::VideoDisabled);
        }
        if self.is_audio_disabled {
            return Err(VideoEncoderError::AudioDisabled);
        }

        let raw = frame.timestamp()?.Duration;
        let video_ts = self.video_timestamp(raw);

        let surface = if frame.width() == self.target_width && frame.height() == self.target_height {
            SendDirectX::new(frame.as_raw_surface().clone())
        } else {
            self.build_padded_surface(frame)?
        };

        self.video_queue.push(QueuedVideo {
            payload: VideoPayload::Surface(surface),
            timestamp: video_ts,
            release: None,
            recycler: None,
        });

        self.audio_sender.send_owned(audio_buffer.to_vec())?;

        self.check_transcode_error()
    }

    /// Sends a raw frame buffer (copies the bytes into the encoder). Returns immediately.
    /// Windows expects BGRA and bottom-to-top layout for this path.
    #[inline]
    pub fn send_frame_buffer(&mut self, buffer: &[u8], timestamp: i64) -> Result<(), VideoEncoderError> {
        if self.is_video_disabled {
            return Err(VideoEncoderError::VideoDisabled);
        }

        let timestamp = self.video_timestamp(timestamp);
        self.video_queue.push(QueuedVideo {
            payload: VideoPayload::Buffer(buffer.to_vec()),
            timestamp,
            release: None,
            recycler: None,
        });

        self.check_transcode_error()
    }

    /// Sends an audio buffer (copied inside the encoder). Returns immediately.
    /// NOTE: The provided `timestamp` is ignored; we use a monotonic audio clock.
    #[inline]
    pub fn send_audio_buffer(
        &mut self,
        buffer: &[u8],
        _timestamp: i64, // ignored to guarantee monotonic audio timing
    ) -> Result<(), VideoEncoderError> {
        if self.is_audio_disabled {
            return Err(VideoEncoderError::AudioDisabled);
        }
        self.send_audio_owned(buffer.to_vec())
    }

    /// Sends an owned audio buffer without blocking. Timestamp is derived from the monotonic
    /// audio sample clock.
    ///
    /// # Errors
    ///
    /// Returns [`VideoEncoderError::AudioDisabled`] when audio is disabled, or a transcode error.
    pub fn send_audio_owned(&mut self, buffer: Vec<u8>) -> Result<(), VideoEncoderError> {
        if self.is_audio_disabled {
            return Err(VideoEncoderError::AudioDisabled);
        }
        self.audio_sender.send_owned(buffer)?;
        self.check_transcode_error()
    }

    /// Finishes the encoding and performs any necessary cleanup.
    #[inline]
    pub fn finish(mut self) -> Result<(), VideoEncoderError> {
        let started = std::time::Instant::now();
        // 1) Close both queues: handlers drain the bounded backlog, then deliver EOS.
        self.video_queue.close();
        self.audio_queue.close();

        // 2) Wait (bounded) for the transcoder to flush and finalize.
        let finished = self.wait_for_transcode(FINALIZE_TIMEOUT);
        self.counters
            .transcode_finalize_nanos
            .store(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        if !finished {
            // Detach the stuck transcode thread so Drop does not block forever; the thread
            // removes the still-locked output file once it eventually releases the stream.
            self.abandoned.store(true, atomic::Ordering::Relaxed);
            self.transcode_thread.take();
            return Err(VideoEncoderError::TranscodeFailed("Finalize timed out".to_string()));
        }
        // 3) Unhook events; errors here must not discard an already finalized file.
        let _ = self.media_stream_source.RemoveStarting(self.starting);
        let _ = self.media_stream_source.RemoveSampleRequested(self.sample_requested);

        match self.transcode_result.lock().clone() {
            Some(Ok(())) => match self.stream_error.lock().clone() {
                Some(message) => Err(VideoEncoderError::TranscodeFailed(message)),
                None => Ok(()),
            },
            Some(Err(message)) => Err(VideoEncoderError::TranscodeFailed(message)),
            None => Err(VideoEncoderError::TranscodeFailed("Transcode did not complete".to_string())),
        }
    }
}

impl Drop for VideoEncoder {
    #[inline]
    fn drop(&mut self) {
        self.video_queue.close();
        self.audio_queue.close();

        if self.transcode_thread.is_some() && !self.wait_for_transcode(FINALIZE_TIMEOUT) {
            self.abandoned.store(true, atomic::Ordering::Relaxed);
            self.transcode_thread.take();
        }

        let _ = self.media_stream_source.RemoveStarting(self.starting);
        let _ = self.media_stream_source.RemoveSampleRequested(self.sample_requested);
    }
}

#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl Send for VideoEncoder {}
