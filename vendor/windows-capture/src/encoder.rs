use std::collections::VecDeque;
use std::fs::{self, File};
use std::path::Path;
use std::sync::atomic::{self, AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use parking_lot::{Condvar, Mutex};
use windows::Foundation::{PropertyValue, TimeSpan, TypedEventHandler};
use windows::Graphics::DirectX::Direct3D11::IDirect3DSurface;
use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapEncoder, BitmapPixelFormat};
use windows::Media::Core::{
    AudioStreamDescriptor, IMediaStreamDescriptor, MediaStreamSample, MediaStreamSource,
    MediaStreamSourceSampleRequestedEventArgs, MediaStreamSourceStartingEventArgs, VideoStreamDescriptor,
};
use windows::Media::MediaProperties::{
    AudioEncodingProperties, ContainerEncodingProperties, H264ProfileIds, HevcProfileIds, MediaEncodingProfile,
    MediaEncodingSubtypes, VideoEncodingProperties,
};
use windows::Media::Transcoding::MediaTranscoder;
use windows::Security::Cryptography::CryptographicBuffer;
use windows::Storage::Streams::{DataReader, IRandomAccessStream, InMemoryRandomAccessStream};
use windows::Storage::{FileAccessMode, StorageFile};
use windows::System::Threading::{ThreadPool, WorkItemHandler, WorkItemOptions, WorkItemPriority};
use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, VARIANT_BOOL};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11RenderTargetView, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGISurface;
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQualityVsSpeed,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncH264CABACEnable, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, ICodecAPI, IMF2DBuffer, IMFAttributes, IMFDXGIDeviceManager, IMFMediaBuffer,
    IMFMediaType, IMFSample, IMFSinkWriter, MF_MT_ALL_SAMPLES_INDEPENDENT, MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
    MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS,
    MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MAX_KEYFRAME_SPACING, MF_MT_MPEG2_PROFILE,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_CHROMA_SITING,
    MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SINK_WRITER_D3D_MANAGER,
    MF_VERSION, MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateAttributes, MFCreateDXGIDeviceManager,
    MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFCreateSinkWriterFromURL,
    MFMediaType_Audio, MFMediaType_Video, MFNominalRange_0_255, MFNominalRange_16_235, MFSTARTUP_NOSOCKET,
    MFShutdown, MFStartup, MFVideoChromaSubsampling_MPEG2, MFVideoFormat_ARGB32, MFVideoFormat_H264,
    MFVideoFormat_HEVC, MFVideoInterlace_Progressive, MFVideoPrimaries_BT709, MFVideoTransFunc_709,
    MFVideoTransferMatrix_BT709, eAVEncCommonRateControlMode_PeakConstrainedVBR, eAVEncH264VProfile_High,
    eAVEncH265VProfile_Main_420_8,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_UI4};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11SurfaceFromDXGISurface, IDirect3DDxgiInterfaceAccess,
};
use windows::core::{GUID, HSTRING, Interface};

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

struct WriterSignal {
    pending: Mutex<bool>,
    cv: Condvar,
}

impl WriterSignal {
    fn new() -> Arc<Self> {
        Arc::new(Self { pending: Mutex::new(false), cv: Condvar::new() })
    }

    fn notify(&self) {
        *self.pending.lock() = true;
        self.cv.notify_one();
    }
}

struct WarmupSlot {
    device: Mutex<Option<SendDirectX<ID3D11Device>>>,
    submitted: AtomicBool,
    ready: AtomicBool,
}

impl WarmupSlot {
    fn new(initially_ready: bool) -> Arc<Self> {
        Arc::new(Self {
            device: Mutex::new(None),
            submitted: AtomicBool::new(initially_ready),
            ready: AtomicBool::new(initially_ready),
        })
    }

    fn submit_device(&self, device: ID3D11Device, signal: &WriterSignal) {
        if !self.submitted.swap(true, Ordering::AcqRel) {
            *self.device.lock() = Some(SendDirectX::new(device));
            signal.notify();
        }
    }

    fn take_device(&self) -> Option<ID3D11Device> {
        self.device.lock().take().map(|d| d.0)
    }

    fn mark_ready(&self) {
        self.ready.store(true, Ordering::Release);
    }

    fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }
}

struct VideoQueueState {
    frames: VecDeque<QueuedVideo>,
    closed: bool,
}

struct VideoQueue {
    state: Mutex<VideoQueueState>,
    cv: Condvar,
    signal: Option<Arc<WriterSignal>>,
    capacity: usize,
    counters: Arc<EncoderCounters>,
}

impl VideoQueue {
    fn new(capacity: usize, counters: Arc<EncoderCounters>, signal: Option<Arc<WriterSignal>>) -> Self {
        let capacity = capacity.max(1);
        Self {
            state: Mutex::new(VideoQueueState { frames: VecDeque::with_capacity(capacity), closed: false }),
            cv: Condvar::new(),
            signal,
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
        if let Some(signal) = &self.signal {
            signal.notify();
        }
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

    fn try_pop(&self) -> Option<QueuedVideo> {
        self.state.lock().frames.pop_front()
    }

    fn peek_ts(&self) -> (Option<i64>, bool) {
        let state = self.state.lock();
        (state.frames.front().map(|f| f.timestamp.Duration), state.closed)
    }

    fn close(&self) {
        let mut state = self.state.lock();
        state.closed = true;
        drop(state);
        self.cv.notify_all();
        if let Some(signal) = &self.signal {
            signal.notify();
        }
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
    signal: Option<Arc<WriterSignal>>,
    counters: Arc<EncoderCounters>,
}

impl AudioQueue {
    fn new(counters: Arc<EncoderCounters>, signal: Option<Arc<WriterSignal>>) -> Self {
        Self {
            state: Mutex::new(AudioQueueState { chunks: VecDeque::new(), bytes: 0, closed: false }),
            cv: Condvar::new(),
            signal,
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
        if let Some(signal) = &self.signal {
            signal.notify();
        }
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

    fn try_pop(&self) -> Option<(Vec<u8>, TimeSpan)> {
        let mut state = self.state.lock();
        let chunk = state.chunks.pop_front();
        if let Some((ref bytes, _)) = chunk {
            state.bytes -= bytes.len();
        }
        chunk
    }

    fn peek_ts(&self) -> (Option<i64>, bool) {
        let state = self.state.lock();
        (state.chunks.front().map(|(_, ts)| ts.Duration), state.closed)
    }

    fn close(&self) {
        let mut state = self.state.lock();
        state.closed = true;
        drop(state);
        self.cv.notify_all();
        if let Some(signal) = &self.signal {
            signal.notify();
        }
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

#[derive(Clone, Copy)]
struct RawVideoConfig {
    sub_type: VideoSettingsSubType,
    bitrate: u32,
    width: u32,
    height: u32,
    frame_rate: u32,
    pixel_aspect_ratio: (u32, u32),
    disabled: bool,
}

#[derive(Clone, Copy)]
struct RawAudioConfig {
    bitrate: u32,
    channel_count: u32,
    sample_rate: u32,
    bit_per_sample: u32,
    sub_type: AudioSettingsSubType,
    disabled: bool,
}

fn set_prop_u32(props: &windows::Media::MediaProperties::MediaPropertySet, key: GUID, value: u32) {
    if let Ok(val) = PropertyValue::CreateUInt32(value) {
        let _ = props.Insert(key, &val);
    }
}

fn apply_bt709_output_tags(properties: &VideoEncodingProperties, frame_rate: u32) {
    if let Ok(props) = properties.Properties() {
        set_prop_u32(&props, MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
        set_prop_u32(&props, MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
        set_prop_u32(&props, MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
        set_prop_u32(&props, MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
        set_prop_u32(&props, MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
        set_prop_u32(&props, MF_MT_VIDEO_CHROMA_SITING, MFVideoChromaSubsampling_MPEG2.0 as u32);
        let gop = frame_rate.max(1).saturating_mul(2).clamp(1, 600);
        set_prop_u32(&props, MF_MT_MAX_KEYFRAME_SPACING, gop);
    }
}

fn apply_bt709_input_tags(properties: &VideoEncodingProperties) {
    if let Ok(props) = properties.Properties() {
        set_prop_u32(&props, MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
        set_prop_u32(&props, MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
        set_prop_u32(&props, MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
        set_prop_u32(&props, MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
        set_prop_u32(&props, MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_0_255.0 as u32);
    }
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

    const fn raw_config(&self) -> RawVideoConfig {
        RawVideoConfig {
            sub_type: self.sub_type,
            bitrate: self.bitrate,
            width: self.width,
            height: self.height,
            frame_rate: self.frame_rate,
            pixel_aspect_ratio: self.pixel_aspect_ratio,
            disabled: self.disabled,
        }
    }

    fn build(self) -> Result<(VideoEncodingProperties, bool), VideoEncoderError> {
        let properties = VideoEncodingProperties::new()?;
        properties.SetSubtype(&self.sub_type.to_hstring())?;
        match self.sub_type {
            VideoSettingsSubType::H264 | VideoSettingsSubType::H264ES => {
                if let Ok(high) = H264ProfileIds::High() {
                    let _ = properties.SetProfileId(high);
                }
                apply_bt709_output_tags(&properties, self.frame_rate);
            }
            VideoSettingsSubType::HEVC | VideoSettingsSubType::HEVCES => {
                if let Ok(main) = HevcProfileIds::MainChromaSubsampling420BitDepth8() {
                    let _ = properties.SetProfileId(main);
                }
                apply_bt709_output_tags(&properties, self.frame_rate);
            }
            _ => {}
        }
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

    const fn raw_config(&self) -> RawAudioConfig {
        RawAudioConfig {
            bitrate: self.bitrate,
            channel_count: self.channel_count,
            sample_rate: self.sample_rate,
            bit_per_sample: self.bit_per_sample,
            sub_type: self.sub_type,
            disabled: self.disabled,
        }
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

    // MSS event tokens (populated only when using the MediaTranscoder fallback/stream path)
    sample_requested: i64,
    media_stream_source: Option<MediaStreamSource>,
    starting: i64,

    // Active backend description (updated once writer/transcoder initializes)
    encoder_info: Arc<Mutex<String>>,

    // SinkWriter cold-start warmup gate (always ready for MediaTranscoder)
    writer_signal: Option<Arc<WriterSignal>>,
    warmup: Arc<WarmupSlot>,

    // Encode/transcode worker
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
    ///
    /// For MP4 files with H.264/HEVC video (and optional AAC audio), this uses a direct Media
    /// Foundation `IMFSinkWriter` + `IMFDXGIDeviceManager` + `ICodecAPI` pipeline with explicit
    /// BT.709 color tags, High profile (H.264), CABAC, PeakConstrainedVBR, 2-second GOP, and
    /// B-frames, eliminating `MediaStreamSource` / ThreadPool churn while preserving bounded
    /// queues and zero-copy `SurfacePool` semantics. Other formats use the upgraded
    /// `MediaTranscoder` path.
    #[inline]
    pub fn new<P: AsRef<Path>>(
        video_settings: VideoSettingsBuilder,
        audio_settings: AudioSettingsBuilder,
        container_settings: ContainerSettingsBuilder,
        path: P,
    ) -> Result<Self, VideoEncoderError> {
        let path = path.as_ref();
        let raw_video = video_settings.raw_config();
        let raw_audio = audio_settings.raw_config();
        let use_sink_writer = !raw_video.disabled
            && container_settings.sub_type == ContainerSettingsSubType::MPEG4
            && matches!(raw_video.sub_type, VideoSettingsSubType::H264 | VideoSettingsSubType::HEVC)
            && (raw_audio.disabled || raw_audio.sub_type == AudioSettingsSubType::AAC);

        if use_sink_writer {
            return Self::new_sink_writer(raw_video, raw_audio, path);
        }

        Self::new_transcoder(video_settings, audio_settings, container_settings, path)
    }

    fn new_sink_writer(
        raw_video: RawVideoConfig,
        raw_audio: RawAudioConfig,
        path: &Path,
    ) -> Result<Self, VideoEncoderError> {
        let cleanup_path = path.to_path_buf();
        File::create(path)?;
        let canonical = fs::canonicalize(path)?.to_string_lossy().into_owned();
        let output_path = canonical.strip_prefix(r"\\?\").unwrap_or(&canonical).to_string();

        let target_width = raw_video.width;
        let target_height = raw_video.height;
        let target_color_format = ColorFormat::Bgra8;

        let audio_sr = raw_audio.sample_rate.max(1);
        let audio_ch = raw_audio.channel_count.max(1);
        let audio_bps = raw_audio.bit_per_sample.max(8);
        let audio_block_align = ((audio_bps / 8) * audio_ch).max(1);

        let signal = WriterSignal::new();
        let warmup = WarmupSlot::new(false);
        let counters = Arc::new(EncoderCounters::default());
        let frame_bytes = u64::from(target_width) * u64::from(target_height) * 4;
        let video_capacity = if frame_bytes > VIDEO_FRAME_LARGE_BYTES {
            VIDEO_QUEUE_CAPACITY_LARGE
        } else {
            VIDEO_QUEUE_CAPACITY_SMALL
        };
        let video_queue = Arc::new(VideoQueue::new(video_capacity, counters.clone(), Some(signal.clone())));
        let audio_queue = Arc::new(AudioQueue::new(counters.clone(), Some(signal.clone())));
        let audio_sender = AudioSender {
            queue: audio_queue.clone(),
            audio_block_align,
            audio_sample_rate: audio_sr,
            samples_sent: Arc::new(AtomicU64::new(0)),
        };

        let codec_label = match raw_video.sub_type {
            VideoSettingsSubType::HEVC => "hevc_main",
            _ => "h264_high",
        };
        let encoder_info = Arc::new(Mutex::new(format!("sink_writer:{codec_label}_pending")));
        let error_notify = Arc::new(AtomicBool::new(false));
        let stream_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let stream_error_notify = Arc::new(AtomicBool::new(false));
        let abandoned = Arc::new(AtomicBool::new(false));
        let transcode_result: Arc<Mutex<Option<Result<(), String>>>> = Arc::new(Mutex::new(None));
        let transcode_done: Arc<(Mutex<bool>, Condvar)> = Arc::new((Mutex::new(false), Condvar::new()));

        let transcode_thread = thread::spawn({
            let video_queue = video_queue.clone();
            let audio_queue = audio_queue.clone();
            let signal = signal.clone();
            let warmup = warmup.clone();
            let counters = counters.clone();
            let encoder_info = encoder_info.clone();
            let error_notify = error_notify.clone();
            let abandoned = abandoned.clone();
            let cleanup_path = cleanup_path.clone();
            let transcode_result = transcode_result.clone();
            let transcode_done = transcode_done.clone();
            move || {
                let outcome = run_sink_writer_thread(
                    raw_video,
                    raw_audio,
                    audio_block_align,
                    &output_path,
                    &video_queue,
                    &audio_queue,
                    &signal,
                    &warmup,
                    &counters,
                    &encoder_info,
                );
                // Ensure any waiter polling is_ready() unblocks even if init failed.
                warmup.mark_ready();
                match outcome {
                    Ok(()) => {
                        *transcode_result.lock() = Some(Ok(()));
                    }
                    Err(err) => {
                        error_notify.store(true, atomic::Ordering::Relaxed);
                        *transcode_result.lock() = Some(Err(err));
                    }
                }
                if abandoned.load(atomic::Ordering::Relaxed) {
                    let _ = fs::remove_file(&cleanup_path);
                }
                let (lock, cv) = &*transcode_done;
                *lock.lock() = true;
                cv.notify_all();
            }
        });

        Ok(Self {
            origin_timestamp: None,
            last_video_timestamp: None,
            video_queue,
            audio_queue,
            audio_sender,
            counters,
            sample_requested: 0,
            media_stream_source: None,
            starting: 0,
            encoder_info,
            writer_signal: Some(signal),
            warmup,
            transcode_thread: Some(transcode_thread),
            transcode_result,
            transcode_done,
            error_notify,
            stream_error,
            stream_error_notify,
            abandoned,
            is_video_disabled: raw_video.disabled,
            is_audio_disabled: raw_audio.disabled,
            target_width,
            target_height,
            target_color_format,
            cached_surface: None,
        })
    }

    fn new_transcoder(
        video_settings: VideoSettingsBuilder,
        audio_settings: AudioSettingsBuilder,
        container_settings: ContainerSettingsBuilder,
        path: &Path,
    ) -> Result<Self, VideoEncoderError> {
        let cleanup_path = path.to_path_buf();
        let media_encoding_profile = MediaEncodingProfile::new()?;
        let codec_tag = match video_settings.sub_type {
            VideoSettingsSubType::H264 | VideoSettingsSubType::H264ES => "h264_high_bt709",
            VideoSettingsSubType::HEVC | VideoSettingsSubType::HEVCES => "hevc_main_bt709",
            _ => "other",
        };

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
        apply_bt709_input_tags(&video_encoding_properties);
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
        let video_queue = Arc::new(VideoQueue::new(video_capacity, counters.clone(), None));
        let audio_queue = Arc::new(AudioQueue::new(counters.clone(), None));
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
        let path = fs::canonicalize(path)?.to_string_lossy().into_owned();
        let path = path.strip_prefix(r"\\?\").unwrap_or(&path);
        let path = Path::new(path);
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

        let encoder_info = Arc::new(Mutex::new(format!("transcoder:{codec_tag}")));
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
            media_stream_source: Some(media_stream_source),
            starting,
            encoder_info,
            writer_signal: None,
            warmup: WarmupSlot::new(true),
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
        let codec_tag = match video_settings.sub_type {
            VideoSettingsSubType::H264 | VideoSettingsSubType::H264ES => "h264_high_bt709",
            VideoSettingsSubType::HEVC | VideoSettingsSubType::HEVCES => "hevc_main_bt709",
            _ => "other",
        };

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
        apply_bt709_input_tags(&video_encoding_properties);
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
        let video_queue = Arc::new(VideoQueue::new(video_capacity, counters.clone(), None));
        let audio_queue = Arc::new(AudioQueue::new(counters.clone(), None));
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

        let encoder_info = Arc::new(Mutex::new(format!("transcoder:{codec_tag}")));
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
            media_stream_source: Some(media_stream_source),
            starting,
            encoder_info,
            writer_signal: None,
            warmup: WarmupSlot::new(true),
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

    /// Returns a compact description of the active encoder backend and accepted codec settings
    /// (e.g. `sink_writer:h264_high_bt709_vbr_gop288_b2_q50_cabac`).
    #[must_use]
    pub fn encoder_info(&self) -> String {
        self.encoder_info.lock().clone()
    }

    /// Returns `true` once the underlying encoder session has finished initializing and is ready
    /// to accept real frames without cold-start queue/pool drops. Always `true` for the
    /// `MediaTranscoder` backend.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.warmup.is_ready()
    }

    /// Supplies the capture D3D11 device from `frame` so the `IMFSinkWriter` worker thread can
    /// initialize eagerly (`IMFDXGIDeviceManager`, `MFCreateSinkWriterFromURL`, `ICodecAPI`,
    /// `BeginWriting`) without leasing a `SurfacePool` slot or anchoring the video timeline.
    ///
    /// Safe to call repeatedly while [`Self::is_ready`] is `false`; returns immediately.
    ///
    /// # Errors
    ///
    /// Returns any initialization error recorded by the encoder thread.
    pub fn warm_up_with_frame(&mut self, frame: &Frame) -> Result<(), VideoEncoderError> {
        if let Some(signal) = &self.writer_signal {
            self.warmup.submit_device(frame.device().clone(), signal);
        }
        self.check_transcode_error()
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
        if let Some(mss) = &self.media_stream_source {
            let _ = mss.RemoveStarting(self.starting);
            let _ = mss.RemoveSampleRequested(self.sample_requested);
        }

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

        if let Some(mss) = &self.media_stream_source {
            let _ = mss.RemoveStarting(self.starting);
            let _ = mss.RemoveSampleRequested(self.sample_requested);
        }
    }
}

#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl Send for VideoEncoder {}

// ---------------------------------------------------------------------------------------------
// Direct Media Foundation IMFSinkWriter backend (primary path for MP4 H.264/HEVC file output)
// ---------------------------------------------------------------------------------------------

const GUID_NULL: GUID = GUID::from_u128(0);

#[inline]
const fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

#[inline]
fn slot_time_100ns(slot: i64, fps: u32) -> i64 {
    ((slot as i128) * 10_000_000i128 / (fps.max(1) as i128)) as i64
}

#[inline]
fn slot_dur_100ns(slot: i64, fps: u32) -> i64 {
    slot_time_100ns(slot + 1, fps) - slot_time_100ns(slot, fps)
}

#[inline]
fn slot_for_ts(ts_100ns: i64, fps: u32) -> i64 {
    let fps_i = fps.max(1) as i128;
    let half = 10_000_000i128 / (2 * fps_i);
    (((ts_100ns as i128) + half) * fps_i / 10_000_000i128).max(0) as i64
}

fn variant_u32(value: u32) -> VARIANT {
    let mut v = VARIANT::default();
    unsafe {
        let inner = &mut *v.Anonymous.Anonymous;
        inner.vt = VT_UI4;
        inner.Anonymous.ulVal = value;
    }
    v
}

fn variant_bool(value: bool) -> VARIANT {
    let mut v = VARIANT::default();
    unsafe {
        let inner = &mut *v.Anonymous.Anonymous;
        inner.vt = VT_BOOL;
        inner.Anonymous.boolVal = VARIANT_BOOL::from(value);
    }
    v
}

fn try_set_codec_u32(api: &ICodecAPI, key: &GUID, value: u32) -> bool {
    let v = variant_u32(value);
    unsafe { api.SetValue(key, &v).is_ok() }
}

fn try_set_codec_bool(api: &ICodecAPI, key: &GUID, value: bool) -> bool {
    let v = variant_bool(value);
    unsafe { api.SetValue(key, &v).is_ok() }
}

struct MfGuard {
    com_uninit: bool,
    mf_shutdown: bool,
}

impl MfGuard {
    fn init() -> Result<Self, String> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com_uninit = hr.is_ok();
        if hr.is_err() && hr != RPC_E_CHANGED_MODE {
            return Err(format!("CoInitializeEx failed: {hr:?}"));
        }
        if let Err(err) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) } {
            if com_uninit {
                unsafe { CoUninitialize() };
            }
            return Err(format!("MFStartup failed: {err}"));
        }
        Ok(Self { com_uninit, mf_shutdown: true })
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        if self.mf_shutdown {
            let _ = unsafe { MFShutdown() };
        }
        if self.com_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

fn build_output_video_type(cfg: RawVideoConfig, with_color_tags: bool, with_chroma_siting: bool) -> windows::core::Result<IMFMediaType> {
    let mt = unsafe { MFCreateMediaType()? };
    let is_hevc = matches!(cfg.sub_type, VideoSettingsSubType::HEVC | VideoSettingsSubType::HEVCES);
    let subtype = if is_hevc { MFVideoFormat_HEVC } else { MFVideoFormat_H264 };
    let profile = if is_hevc { eAVEncH265VProfile_Main_420_8.0 as u32 } else { eAVEncH264VProfile_High.0 as u32 };
    let fps = cfg.frame_rate.max(1);
    let gop = fps.saturating_mul(2).clamp(1, 600);
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        mt.SetUINT32(&MF_MT_AVG_BITRATE, cfg.bitrate)?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(cfg.width, cfg.height))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(cfg.pixel_aspect_ratio.0.max(1), cfg.pixel_aspect_ratio.1.max(1)))?;
        mt.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
        mt.SetUINT32(&MF_MT_MAX_KEYFRAME_SPACING, gop)?;
        if with_color_tags {
            mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
            mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
            mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            if with_chroma_siting {
                mt.SetUINT32(&MF_MT_VIDEO_CHROMA_SITING, MFVideoChromaSubsampling_MPEG2.0 as u32)?;
            }
        }
    }
    Ok(mt)
}

fn build_input_video_type(cfg: RawVideoConfig, bottom_up_buffer: bool, with_color_tags: bool) -> windows::core::Result<IMFMediaType> {
    let mt = unsafe { MFCreateMediaType()? };
    let fps = cfg.frame_rate.max(1);
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_ARGB32)?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(cfg.width, cfg.height))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(cfg.pixel_aspect_ratio.0.max(1), cfg.pixel_aspect_ratio.1.max(1)))?;
        mt.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        if bottom_up_buffer {
            let neg_stride = -((cfg.width as i32).saturating_mul(4));
            mt.SetUINT32(&MF_MT_DEFAULT_STRIDE, neg_stride as u32)?;
        }
        if with_color_tags {
            mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
            mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
            mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_0_255.0 as u32)?;
        }
    }
    Ok(mt)
}

struct SinkWriterSession {
    writer: IMFSinkWriter,
    video_stream: u32,
    audio_stream: Option<u32>,
    _device_manager: Option<IMFDXGIDeviceManager>,
    d3d_device: Option<ID3D11Device>,
    d3d_context: Option<ID3D11DeviceContext>,
    dup_texture: Option<ID3D11Texture2D>,
    dup_buffer: Option<Vec<u8>>,
    use_surface: bool,
}

fn create_sink_writer_session(
    raw_video: RawVideoConfig,
    raw_audio: RawAudioConfig,
    audio_block_align: u32,
    output_path: &str,
    init_device: Option<ID3D11Device>,
    first_surface: Option<&IDirect3DSurface>,
) -> Result<(SinkWriterSession, String), String> {
    let is_hevc = matches!(raw_video.sub_type, VideoSettingsSubType::HEVC | VideoSettingsSubType::HEVCES);
    let fps = raw_video.frame_rate.max(1);
    let gop = fps.saturating_mul(2).clamp(1, 600);
    let max_bitrate = ((u64::from(raw_video.bitrate) * 3) / 2).min(u64::from(u32::MAX)) as u32;

    let mut d3d_device: Option<ID3D11Device> = None;
    let mut d3d_context: Option<ID3D11DeviceContext> = None;
    let mut device_manager: Option<IMFDXGIDeviceManager> = None;

    let resolved_device = if let Some(dev) = init_device {
        Some(dev)
    } else if let Some(surface) = first_surface {
        let access: IDirect3DDxgiInterfaceAccess = surface.cast().map_err(|e| format!("DXGI access cast: {e}"))?;
        let texture: ID3D11Texture2D = unsafe { access.GetInterface() }.map_err(|e| format!("GetInterface tex: {e}"))?;
        let device: ID3D11Device = unsafe { texture.GetDevice() }.map_err(|e| format!("tex.GetDevice: {e}"))?;
        Some(device)
    } else {
        None
    };
    let use_surface = resolved_device.is_some();

    if let Some(device) = resolved_device {
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        let context = unsafe { device.GetImmediateContext() }.map_err(|e| format!("GetImmediateContext: {e}"))?;
        let mut reset_token = 0u32;
        let mut mgr: Option<IMFDXGIDeviceManager> = None;
        unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr) }
            .map_err(|e| format!("MFCreateDXGIDeviceManager: {e}"))?;
        let mgr = mgr.ok_or_else(|| "MFCreateDXGIDeviceManager returned None".to_string())?;
        unsafe { mgr.ResetDevice(&device, reset_token) }.map_err(|e| format!("ResetDevice: {e}"))?;
        device_manager = Some(mgr);
        d3d_device = Some(device);
        d3d_context = Some(context);
    }

    let mut attrs: Option<IMFAttributes> = None;
    unsafe { MFCreateAttributes(&mut attrs, 3) }.map_err(|e| format!("MFCreateAttributes: {e}"))?;
    let attrs = attrs.ok_or_else(|| "MFCreateAttributes returned None".to_string())?;
    unsafe {
        attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1).map_err(|e| format!("HW attr: {e}"))?;
        if let Some(ref mgr) = device_manager {
            attrs.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, mgr).map_err(|e| format!("D3D manager attr: {e}"))?;
        }
    }

    let url = HSTRING::from(output_path);
    // Try full BT.709 + chroma siting first; fall back cleanly if a driver rejects a tag.
    let attempts = [(true, true, true), (true, false, true), (true, false, false), (false, false, false)];
    let mut last_err = String::new();
    let mut chosen: Option<(IMFSinkWriter, u32, bool, bool)> = None;

    for (out_color, out_chroma, in_color) in attempts {
        let writer = match unsafe { MFCreateSinkWriterFromURL(&url, None, &attrs) } {
            Ok(w) => w,
            Err(e) => return Err(format!("MFCreateSinkWriterFromURL: {e}")),
        };
        let out_mt = match build_output_video_type(raw_video, out_color, out_chroma) {
            Ok(mt) => mt,
            Err(e) => {
                last_err = format!("out_mt: {e}");
                continue;
            }
        };
        let video_stream = match unsafe { writer.AddStream(&out_mt) } {
            Ok(idx) => idx,
            Err(e) => {
                last_err = format!("AddStream(video): {e}");
                continue;
            }
        };
        let in_mt = match build_input_video_type(raw_video, !use_surface, in_color) {
            Ok(mt) => mt,
            Err(e) => {
                last_err = format!("in_mt: {e}");
                continue;
            }
        };
        match unsafe { writer.SetInputMediaType(video_stream, &in_mt, None) } {
            Ok(()) => {
                chosen = Some((writer, video_stream, out_color, in_color));
                break;
            }
            Err(e) => {
                last_err = format!("SetInputMediaType(video color={out_color}/{out_chroma}/{in_color}): {e}");
            }
        }
    }

    let (writer, video_stream, out_color_ok, in_color_ok) = chosen.ok_or(last_err)?;

    let audio_stream = if !raw_audio.disabled {
        let sr = raw_audio.sample_rate.max(1);
        let ch = raw_audio.channel_count.max(1);
        let bps = raw_audio.bit_per_sample.max(8);
        let out_audio = unsafe { MFCreateMediaType() }.map_err(|e| format!("out_audio MT: {e}"))?;
        unsafe {
            out_audio.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).map_err(|e| e.to_string())?;
            out_audio.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC).map_err(|e| e.to_string())?;
            out_audio.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sr).map_err(|e| e.to_string())?;
            out_audio.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, ch).map_err(|e| e.to_string())?;
            out_audio.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, bps).map_err(|e| e.to_string())?;
            out_audio.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, raw_audio.bitrate / 8).map_err(|e| e.to_string())?;
        }
        let stream_idx = unsafe { writer.AddStream(&out_audio) }.map_err(|e| format!("AddStream(audio): {e}"))?;
        let in_audio = unsafe { MFCreateMediaType() }.map_err(|e| format!("in_audio MT: {e}"))?;
        unsafe {
            in_audio.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).map_err(|e| e.to_string())?;
            in_audio.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM).map_err(|e| e.to_string())?;
            in_audio.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sr).map_err(|e| e.to_string())?;
            in_audio.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, ch).map_err(|e| e.to_string())?;
            in_audio.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, bps).map_err(|e| e.to_string())?;
            in_audio.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, audio_block_align).map_err(|e| e.to_string())?;
            in_audio.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, sr.saturating_mul(audio_block_align)).map_err(|e| e.to_string())?;
        }
        unsafe { writer.SetInputMediaType(stream_idx, &in_audio, None) }
            .map_err(|e| format!("SetInputMediaType(audio): {e}"))?;
        Some(stream_idx)
    } else {
        None
    };

    // Configure hardware encoder knobs via ICodecAPI before BeginWriting().
    let mut flags = Vec::with_capacity(8);
    flags.push(if is_hevc { "hevc_main" } else { "h264_high" }.to_string());
    if out_color_ok {
        flags.push(if in_color_ok { "bt709" } else { "bt709_out" }.to_string());
    }
    let mut raw_api = std::ptr::null_mut();
    if unsafe { writer.GetServiceForStream(video_stream, &GUID_NULL, &ICodecAPI::IID, &mut raw_api) }.is_ok()
        && !raw_api.is_null()
    {
        let api = unsafe { ICodecAPI::from_raw(raw_api) };
        if try_set_codec_u32(
            &api,
            &CODECAPI_AVEncCommonRateControlMode,
            eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32,
        ) {
            flags.push("vbr".to_string());
            let _ = try_set_codec_u32(&api, &CODECAPI_AVEncCommonMeanBitRate, raw_video.bitrate);
            let _ = try_set_codec_u32(&api, &CODECAPI_AVEncCommonMaxBitRate, max_bitrate);
        }
        if try_set_codec_u32(&api, &CODECAPI_AVEncMPVGOPSize, gop) {
            flags.push(format!("gop{gop}"));
        }
        if try_set_codec_u32(&api, &CODECAPI_AVEncMPVDefaultBPictureCount, 2) {
            flags.push("b2".to_string());
        }
        if try_set_codec_u32(&api, &CODECAPI_AVEncCommonQualityVsSpeed, 50) {
            flags.push("q50".to_string());
        }
        if !is_hevc && try_set_codec_bool(&api, &CODECAPI_AVEncH264CABACEnable, true) {
            flags.push("cabac".to_string());
        }
    }

    unsafe { writer.BeginWriting() }.map_err(|e| format!("BeginWriting: {e}"))?;

    let info = format!("sink_writer:{}", flags.join("_"));
    Ok((
        SinkWriterSession {
            writer,
            video_stream,
            audio_stream,
            _device_manager: device_manager,
            d3d_device,
            d3d_context,
            dup_texture: None,
            dup_buffer: None,
            use_surface,
        },
        info,
    ))
}

fn ensure_dup_texture(
    device: &ID3D11Device,
    slot: &mut Option<ID3D11Texture2D>,
    source: &ID3D11Texture2D,
) -> Option<ID3D11Texture2D> {
    let mut src_desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { source.GetDesc(&mut src_desc) };
    let needs_new = slot.as_ref().is_none_or(|tex| {
        let mut d = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut d) };
        d.Width != src_desc.Width || d.Height != src_desc.Height || d.Format != src_desc.Format
    });
    if needs_new {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: src_desc.Width,
            Height: src_desc.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: src_desc.Format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex = None;
        unsafe {
            if device.CreateTexture2D(&desc, None, Some(&mut tex)).is_err() {
                return None;
            }
        }
        *slot = tex;
    }
    slot.clone()
}

fn write_texture_sample(
    writer: &IMFSinkWriter,
    stream: u32,
    texture: &ID3D11Texture2D,
    time_100ns: i64,
    dur_100ns: i64,
) -> Result<(), String> {
    let buffer: IMFMediaBuffer = unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false) }
        .map_err(|e| format!("MFCreateDXGISurfaceBuffer: {e}"))?;
    if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>()
        && let Ok(len) = unsafe { buf2d.GetContiguousLength() }
    {
        let _ = unsafe { buffer.SetCurrentLength(len) };
    }
    let sample: IMFSample = unsafe { MFCreateSample() }.map_err(|e| format!("MFCreateSample: {e}"))?;
    unsafe {
        sample.AddBuffer(&buffer).map_err(|e| format!("AddBuffer: {e}"))?;
        sample.SetSampleTime(time_100ns).map_err(|e| format!("SetSampleTime: {e}"))?;
        sample.SetSampleDuration(dur_100ns).map_err(|e| format!("SetSampleDuration: {e}"))?;
        writer.WriteSample(stream, &sample).map_err(|e| format!("WriteSample(video): {e}"))?;
    }
    Ok(())
}

fn write_memory_sample(
    writer: &IMFSinkWriter,
    stream: u32,
    bytes: &[u8],
    time_100ns: i64,
    dur_100ns: i64,
) -> Result<(), String> {
    let len = u32::try_from(bytes.len()).map_err(|_| "Sample too large".to_string())?;
    let buffer = unsafe { MFCreateMemoryBuffer(len) }.map_err(|e| format!("MFCreateMemoryBuffer: {e}"))?;
    unsafe {
        let mut ptr = std::ptr::null_mut();
        buffer.Lock(&mut ptr, None, None).map_err(|e| format!("buffer.Lock: {e}"))?;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        buffer.Unlock().map_err(|e| format!("buffer.Unlock: {e}"))?;
        buffer.SetCurrentLength(len).map_err(|e| format!("SetCurrentLength: {e}"))?;
    }
    let sample = unsafe { MFCreateSample() }.map_err(|e| format!("MFCreateSample: {e}"))?;
    unsafe {
        sample.AddBuffer(&buffer).map_err(|e| format!("AddBuffer: {e}"))?;
        sample.SetSampleTime(time_100ns).map_err(|e| format!("SetSampleTime: {e}"))?;
        sample.SetSampleDuration(dur_100ns).map_err(|e| format!("SetSampleDuration: {e}"))?;
        writer.WriteSample(stream, &sample).map_err(|e| format!("WriteSample: {e}"))?;
    }
    Ok(())
}

fn write_video_frame(
    session: &mut SinkWriterSession,
    frame: QueuedVideo,
    next_slot: &mut i64,
    fps: u32,
    counters: &EncoderCounters,
) -> Result<(), String> {
    let QueuedVideo { payload, timestamp, release, recycler } = frame;
    let max_dup_gap = i64::from(fps.max(1)).min(60);
    let raw_slot = slot_for_ts(timestamp.Duration, fps);
    let target_slot = if *next_slot == 0 {
        0
    } else if raw_slot < *next_slot {
        *next_slot
    } else {
        raw_slot
    };

    // Fill CFR slot gaps using our single reusable GPU/CPU copy (never holding a ref on pooled textures).
    if target_slot > *next_slot {
        let gap = (target_slot - *next_slot).min(max_dup_gap);
        let fill_start = target_slot - gap;
        let start = if *next_slot < fill_start { fill_start } else { *next_slot };
        if session.use_surface {
            if let Some(dup_tex) = session.dup_texture.clone() {
                for s in start..target_slot {
                    write_texture_sample(
                        &session.writer,
                        session.video_stream,
                        &dup_tex,
                        slot_time_100ns(s, fps),
                        slot_dur_100ns(s, fps),
                    )?;
                }
            }
        } else if let Some(dup_buf) = session.dup_buffer.as_deref() {
            for s in start..target_slot {
                write_memory_sample(
                    &session.writer,
                    session.video_stream,
                    dup_buf,
                    slot_time_100ns(s, fps),
                    slot_dur_100ns(s, fps),
                )?;
            }
        }
    }

    let sample_time = slot_time_100ns(target_slot, fps);
    let sample_dur = slot_dur_100ns(target_slot, fps);

    match payload {
        VideoPayload::Surface(surface) => {
            let access: IDirect3DDxgiInterfaceAccess =
                surface.0.cast().map_err(|e| format!("DXGI access cast: {e}"))?;
            let texture: ID3D11Texture2D =
                unsafe { access.GetInterface() }.map_err(|e| format!("GetInterface tex: {e}"))?;
            write_texture_sample(&session.writer, session.video_stream, &texture, sample_time, sample_dur)?;
            if let (Some(dev), Some(ctx)) = (&session.d3d_device, &session.d3d_context)
                && let Some(dup) = ensure_dup_texture(dev, &mut session.dup_texture, &texture)
            {
                unsafe { ctx.CopyResource(&dup, &texture) };
            }
            drop(texture);
            drop(access);
            drop(surface);
        }
        VideoPayload::Buffer(bytes) => {
            write_memory_sample(&session.writer, session.video_stream, &bytes, sample_time, sample_dur)?;
            match session.dup_buffer.as_mut() {
                Some(dup) => {
                    dup.resize(bytes.len(), 0);
                    dup.copy_from_slice(&bytes);
                }
                None => {
                    session.dup_buffer = Some(bytes.clone());
                }
            }
            if let Some(recycler) = recycler {
                recycler(bytes);
            }
        }
    }

    drop(release);
    *next_slot = target_slot + 1;
    counters.encoded_frames.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

fn write_audio_chunk(
    session: &SinkWriterSession,
    bytes: Vec<u8>,
    timestamp: TimeSpan,
    audio_block_align: u32,
    sample_rate: u32,
    counters: &EncoderCounters,
) -> Result<(), String> {
    let Some(audio_stream) = session.audio_stream else {
        return Ok(());
    };
    let frames = (bytes.len() as u32) / audio_block_align.max(1);
    let duration_100ns = (i64::from(frames) * 10_000_000i64) / i64::from(sample_rate.max(1));
    write_memory_sample(&session.writer, audio_stream, &bytes, timestamp.Duration, duration_100ns)?;
    counters.audio_chunks_sent.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

fn wait_for_signal(signal: &WriterSignal, video_queue: &VideoQueue, audio_queue: &AudioQueue) -> bool {
    let mut pending = signal.pending.lock();
    let (v_ts, v_closed) = video_queue.peek_ts();
    let (a_ts, a_closed) = audio_queue.peek_ts();
    if v_ts.is_none() && a_ts.is_none() {
        if v_closed && a_closed {
            return false;
        }
        if !*pending {
            signal.cv.wait(&mut pending);
        }
    }
    *pending = false;
    true
}

#[allow(clippy::too_many_arguments)]
fn run_sink_writer_thread(
    raw_video: RawVideoConfig,
    raw_audio: RawAudioConfig,
    audio_block_align: u32,
    output_path: &str,
    video_queue: &VideoQueue,
    audio_queue: &AudioQueue,
    signal: &WriterSignal,
    warmup: &WarmupSlot,
    counters: &EncoderCounters,
    encoder_info: &Mutex<String>,
) -> Result<(), String> {
    let _mf = MfGuard::init()?;
    let fps = raw_video.frame_rate.max(1);

    // Wait for either an eager warmup D3D11 device (from warm_up_with_frame) or the first video frame.
    let mut pending_first_video: Option<QueuedVideo> = None;
    let init_device: Option<ID3D11Device> = loop {
        if let Some(dev) = warmup.take_device() {
            break Some(dev);
        }
        if let Some(frame) = video_queue.try_pop() {
            pending_first_video = Some(frame);
            break None;
        }
        let (_, v_closed) = video_queue.peek_ts();
        if v_closed {
            while audio_queue.try_pop().is_some() {}
            return Ok(());
        }
        let mut pending = signal.pending.lock();
        let has_dev = warmup.device.lock().is_some();
        let (v_ts, v_closed) = video_queue.peek_ts();
        if !has_dev && v_ts.is_none() && !v_closed && !*pending {
            signal.cv.wait(&mut pending);
        }
        *pending = false;
    };

    let first_surface = pending_first_video.as_ref().and_then(|v| match &v.payload {
        VideoPayload::Surface(surface) => Some(&surface.0),
        VideoPayload::Buffer(_) => None,
    });
    let (mut session, info) = match create_sink_writer_session(
        raw_video,
        raw_audio,
        audio_block_align,
        output_path,
        init_device,
        first_surface,
    ) {
        Ok(res) => res,
        Err(err) => {
            if let Some(frame) = pending_first_video.take() {
                frame.discard();
            }
            return Err(err);
        }
    };
    *encoder_info.lock() = info;
    warmup.mark_ready();

    let mut next_slot = 0i64;
    if let Some(first_video) = pending_first_video.take() {
        write_video_frame(&mut session, first_video, &mut next_slot, fps, counters)?;
    }

    loop {
        let (v_ts, v_closed) = video_queue.peek_ts();
        let (a_ts, a_closed) = audio_queue.peek_ts();
        match (v_ts, a_ts) {
            (Some(vt), Some(at)) => {
                if vt <= at {
                    if let Some(frame) = video_queue.try_pop() {
                        write_video_frame(&mut session, frame, &mut next_slot, fps, counters)?;
                    }
                } else if let Some((bytes, ts)) = audio_queue.try_pop() {
                    write_audio_chunk(&session, bytes, ts, audio_block_align, raw_audio.sample_rate, counters)?;
                }
            }
            (Some(_), None) => {
                if let Some(frame) = video_queue.try_pop() {
                    write_video_frame(&mut session, frame, &mut next_slot, fps, counters)?;
                }
            }
            (None, Some(_)) => {
                if let Some((bytes, ts)) = audio_queue.try_pop() {
                    write_audio_chunk(&session, bytes, ts, audio_block_align, raw_audio.sample_rate, counters)?;
                }
            }
            (None, None) => {
                if v_closed && a_closed {
                    break;
                }
                if !wait_for_signal(signal, video_queue, audio_queue) {
                    break;
                }
            }
        }
    }

    // Drain any final audio chunks pushed just before close became visible.
    while let Some((bytes, ts)) = audio_queue.try_pop() {
        write_audio_chunk(&session, bytes, ts, audio_block_align, raw_audio.sample_rate, counters)?;
    }

    // If warmup completed but 0 video frames were ever pushed, skip Finalize cleanly.
    if next_slot == 0 {
        return Ok(());
    }

    unsafe { session.writer.Finalize() }.map_err(|e| format!("SinkWriter::Finalize: {e}"))?;
    Ok(())
}
