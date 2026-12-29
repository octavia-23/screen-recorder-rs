use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, IAudioCaptureClient, IAudioClient,
    IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEXTENSIBLE, eCapture, eConsole,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::core::GUID;

use crate::audio::AudioSpec;

const OUTPUT_CHANNELS: usize = 2;
const SAMPLE_BYTES: usize = 2;
const FRAME_BYTES: usize = OUTPUT_CHANNELS * SAMPLE_BYTES;
const MAX_QUEUED_SECONDS: usize = 2;

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

#[derive(Clone, Copy)]
enum SampleFormat {
    Float32,
    Int16,
}

pub struct Microphone {
    buffer: Arc<Mutex<Vec<u8>>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    spec: AudioSpec,
}

impl Microphone {
    pub fn start() -> Result<Self, String> {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_sender, ready_receiver) = mpsc::channel::<Result<AudioSpec, String>>();

        let worker_buffer = buffer.clone();
        let worker_stop = stop.clone();
        let worker = std::thread::spawn(move || {
            capture_loop(worker_buffer, worker_stop, ready_sender);
        });

        match ready_receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(spec)) => Ok(Self {
                buffer,
                stop,
                worker: Some(worker),
                spec,
            }),
            Ok(Err(err)) => {
                stop.store(true, Ordering::Relaxed);
                let _ = worker.join();
                Err(err)
            }
            Err(_) => {
                stop.store(true, Ordering::Relaxed);
                Err("Timed out while starting microphone".into())
            }
        }
    }

    pub fn spec(&self) -> AudioSpec {
        self.spec
    }

    pub fn take_samples(&self) -> Vec<u8> {
        let mut queue = self.buffer.lock().unwrap();
        if queue.is_empty() {
            Vec::new()
        } else {
            std::mem::take(&mut *queue)
        }
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct CaptureSession {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    format: SampleFormat,
    source_channels: usize,
    spec: AudioSpec,
}

fn open_input() -> Result<CaptureSession, String> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|err| format!("Failed to create audio device enumerator: {err}"))?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eCapture, eConsole)
            .map_err(|err| format!("No default microphone found: {err}"))?;
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|err| format!("Failed to activate microphone: {err}"))?;

        let mix_ptr = client
            .GetMixFormat()
            .map_err(|err| format!("Failed to query microphone mix format: {err}"))?;
        let mix = *mix_ptr;
        let source_channels = mix.nChannels as usize;
        let sample_rate = mix.nSamplesPerSec;
        let bits = mix.wBitsPerSample;
        let tag = mix.wFormatTag;
        let subtype = if tag == WAVE_FORMAT_EXTENSIBLE && mix.cbSize >= 22 {
            let ext = *(mix_ptr as *const WAVEFORMATEXTENSIBLE);
            Some(ext.SubFormat)
        } else {
            None
        };

        let format = match (tag, bits) {
            (WAVE_FORMAT_IEEE_FLOAT, 32) => SampleFormat::Float32,
            (WAVE_FORMAT_PCM, 16) => SampleFormat::Int16,
            (WAVE_FORMAT_EXTENSIBLE, 32) if subtype == Some(SUBTYPE_IEEE_FLOAT) => {
                SampleFormat::Float32
            }
            (WAVE_FORMAT_EXTENSIBLE, 16) if subtype == Some(SUBTYPE_PCM) => SampleFormat::Int16,
            _ => {
                CoTaskMemFree(Some(mix_ptr as _));
                return Err(format!(
                    "Unsupported microphone format (tag {tag:#x}, {bits}-bit, {source_channels} channels)"
                ));
            }
        };

        let init = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 1_000_000, 0, mix_ptr, None);
        CoTaskMemFree(Some(mix_ptr as _));
        init.map_err(|err| format!("Failed to initialize microphone: {err}"))?;

        let capture: IAudioCaptureClient = client
            .GetService()
            .map_err(|err| format!("Failed to get microphone capture client: {err}"))?;
        client
            .Start()
            .map_err(|err| format!("Failed to start microphone: {err}"))?;

        Ok(CaptureSession {
            client,
            capture,
            format,
            source_channels: source_channels.max(1),
            spec: AudioSpec {
                sample_rate,
                channels: OUTPUT_CHANNELS as u32,
            },
        })
    }
}

fn capture_loop(buffer: Arc<Mutex<Vec<u8>>>, stop: Arc<AtomicBool>, ready: Sender<Result<AudioSpec, String>>) {
    let com_initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };

    let session = match open_input() {
        Ok(session) => session,
        Err(err) => {
            let _ = ready.send(Err(err));
            if com_initialized {
                unsafe { CoUninitialize() };
            }
            return;
        }
    };

    let _ = ready.send(Ok(session.spec));

    let max_queued = (session.spec.sample_rate as usize)
        .saturating_mul(FRAME_BYTES)
        .saturating_mul(MAX_QUEUED_SECONDS);

    unsafe {
        while !stop.load(Ordering::Relaxed) {
            let mut packet = match session.capture.GetNextPacketSize() {
                Ok(size) => size,
                Err(_) => break,
            };
            let mut produced: Vec<u8> = Vec::new();

            while packet > 0 {
                let mut data: *mut u8 = std::ptr::null_mut();
                let mut frames: u32 = 0;
                let mut flags: u32 = 0;
                if session
                    .capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                    .is_err()
                {
                    break;
                }

                if frames > 0 {
                    let output_frames = frames as usize;
                    produced.reserve(output_frames * FRAME_BYTES);
                    let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                    if silent || data.is_null() {
                        produced.extend(std::iter::repeat_n(0u8, output_frames * FRAME_BYTES));
                    } else {
                        let source_channels = session.source_channels;
                        match session.format {
                            SampleFormat::Float32 => {
                                let slice = std::slice::from_raw_parts(
                                    data as *const f32,
                                    output_frames * source_channels,
                                );
                                for frame in 0..output_frames {
                                    for out_channel in 0..OUTPUT_CHANNELS {
                                        let source_channel = out_channel.min(source_channels - 1);
                                        let sample = slice[frame * source_channels + source_channel];
                                        let value = (sample.clamp(-1.0, 1.0) * 32767.0) as i16;
                                        produced.extend_from_slice(&value.to_le_bytes());
                                    }
                                }
                            }
                            SampleFormat::Int16 => {
                                let slice = std::slice::from_raw_parts(
                                    data as *const i16,
                                    output_frames * source_channels,
                                );
                                for frame in 0..output_frames {
                                    for out_channel in 0..OUTPUT_CHANNELS {
                                        let source_channel = out_channel.min(source_channels - 1);
                                        let value = slice[frame * source_channels + source_channel];
                                        produced.extend_from_slice(&value.to_le_bytes());
                                    }
                                }
                            }
                        }
                    }
                }

                let _ = session.capture.ReleaseBuffer(frames);
                packet = match session.capture.GetNextPacketSize() {
                    Ok(size) => size,
                    Err(_) => 0,
                };
            }

            if !produced.is_empty() {
                let mut queue = buffer.lock().unwrap();
                queue.extend_from_slice(&produced);
                if queue.len() > max_queued {
                    let excess = queue.len() - max_queued;
                    let drop_bytes = excess.div_ceil(FRAME_BYTES) * FRAME_BYTES;
                    let drop_len = drop_bytes.min(queue.len());
                    queue.drain(..drop_len);
                }
            }

            std::thread::sleep(Duration::from_millis(8));
        }

        let _ = session.client.Stop();
    }

    drop(session);
    if com_initialized {
        unsafe { CoUninitialize() };
    }
}

/// Sample-wise saturating add of two interleaved i16 LE stereo buffers.
/// Output length is `max(a.len(), b.len()) / 2 * 2`; missing tail samples count as 0.
pub fn mix_pcm(a: &[u8], b: &[u8]) -> Vec<u8> {
    let samples = a.len().max(b.len()) / SAMPLE_BYTES;
    let mut out = Vec::with_capacity(samples * SAMPLE_BYTES);
    for index in 0..samples {
        let offset = index * SAMPLE_BYTES;
        let sum = sample_at(a, offset) as i32 + sample_at(b, offset) as i32;
        let value = sum.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
}

/// Linear-interpolation resample of interleaved i16 LE stereo from `from_rate` to `to_rate`.
/// Returns a copy unchanged when `from_rate == 0` or the rates are equal, otherwise whole stereo frames.
pub fn resample_to_stereo(input: &[u8], from_rate: u32, to_rate: u32) -> Vec<u8> {
    if from_rate == 0 || from_rate == to_rate {
        return input.to_vec();
    }
    if to_rate == 0 {
        return Vec::new();
    }

    let input_frames = input.len() / FRAME_BYTES;
    if input_frames == 0 {
        return Vec::new();
    }

    let output_frames = ((input_frames as u64 * to_rate as u64 * 2 + from_rate as u64)
        / (from_rate as u64 * 2)) as usize;
    let mut out = Vec::with_capacity(output_frames * FRAME_BYTES);
    let last_frame = input_frames - 1;
    let step = from_rate as f64 / to_rate as f64;

    for index in 0..output_frames {
        let position = index as f64 * step;
        let base = position.floor() as usize;
        if base >= last_frame {
            let (left, right) = stereo_frame_at(input, last_frame);
            out.extend_from_slice(&left.to_le_bytes());
            out.extend_from_slice(&right.to_le_bytes());
            continue;
        }
        let frac = position - base as f64;
        let (l0, r0) = stereo_frame_at(input, base);
        let (l1, r1) = stereo_frame_at(input, base + 1);
        let left = (l0 as f64 + (l1 as f64 - l0 as f64) * frac).round() as i16;
        let right = (r0 as f64 + (r1 as f64 - r0 as f64) * frac).round() as i16;
        out.extend_from_slice(&left.to_le_bytes());
        out.extend_from_slice(&right.to_le_bytes());
    }

    out
}

fn sample_at(bytes: &[u8], offset: usize) -> i16 {
    match bytes.get(offset..offset + SAMPLE_BYTES) {
        Some(pair) => i16::from_le_bytes([pair[0], pair[1]]),
        None => 0,
    }
}

fn stereo_frame_at(bytes: &[u8], index: usize) -> (i16, i16) {
    let offset = index * FRAME_BYTES;
    (sample_at(bytes, offset), sample_at(bytes, offset + SAMPLE_BYTES))
}
