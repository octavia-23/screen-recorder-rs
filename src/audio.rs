use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
    IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};

const OUTPUT_CHANNELS: usize = 2;
const MAX_QUEUED_SECONDS: usize = 2;

#[derive(Clone, Copy, Debug)]
pub struct AudioSpec {
    pub sample_rate: u32,
    pub channels: u32,
}

#[derive(Clone, Copy)]
enum SampleFormat {
    Float32,
    Int16,
}

pub struct SystemAudio {
    buffer: Arc<Mutex<Vec<u8>>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    spec: AudioSpec,
}

impl SystemAudio {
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
                Err("Timed out while starting system audio".into())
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

impl Drop for SystemAudio {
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

fn open_loopback() -> Result<CaptureSession, String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|err| err.to_string())?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|err| err.to_string())?;
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|err| err.to_string())?;

        let mix_ptr = client.GetMixFormat().map_err(|err| err.to_string())?;
        let mix = *mix_ptr;
        let source_channels = mix.nChannels as usize;
        let sample_rate = mix.nSamplesPerSec;
        let bits = mix.wBitsPerSample;
        let format = match bits {
            32 => SampleFormat::Float32,
            16 => SampleFormat::Int16,
            other => {
                CoTaskMemFree(Some(mix_ptr as _));
                return Err(format!("Unsupported system audio format ({other}-bit)"));
            }
        };

        let init = client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK,
            1_000_000,
            0,
            mix_ptr,
            None,
        );
        CoTaskMemFree(Some(mix_ptr as _));
        init.map_err(|err| err.to_string())?;

        let capture: IAudioCaptureClient = client.GetService().map_err(|err| err.to_string())?;
        client.Start().map_err(|err| err.to_string())?;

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
    let session = match open_loopback() {
        Ok(session) => session,
        Err(err) => {
            let _ = ready.send(Err(err));
            return;
        }
    };

    let _ = ready.send(Ok(session.spec));

    let max_queued = (session.spec.sample_rate as usize)
        .saturating_mul(OUTPUT_CHANNELS)
        .saturating_mul(2)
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
                produced.reserve(output_frames * OUTPUT_CHANNELS * 2);
                let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                if silent || data.is_null() {
                    produced.extend(std::iter::repeat_n(0u8, output_frames * OUTPUT_CHANNELS * 2));
                } else {
                    let source_channels = session.source_channels;
                    match session.format {
                        SampleFormat::Float32 => {
                            let slice =
                                std::slice::from_raw_parts(data as *const f32, output_frames * source_channels);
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
                            let slice =
                                std::slice::from_raw_parts(data as *const i16, output_frames * source_channels);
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
            if queue.len() < max_queued {
                queue.extend_from_slice(&produced);
            }
        }

        std::thread::sleep(Duration::from_millis(8));
    }

    let _ = session.client.Stop();
    }
}
