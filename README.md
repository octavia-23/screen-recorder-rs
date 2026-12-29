# screen-recorder-rs

A lightweight, native Windows screen recorder built in **Rust** using **`gpui`**, **Windows Graphics Capture**, a **zero-copy D3D11 pipeline**, and **Media Foundation `IMFSinkWriter` + `ICodecAPI`**.

Designed to keep memory flat (~233–327 MB peak WS at 1080p144), stop almost instantaneously (~0.2 s), and preserve accurate frame pacing and BT.709 color.

## Features

- **Zero-copy GPU capture & encode:** Captures directly to D3D11 textures via a bounded `SurfacePool` (`3` small / `8` large queued frames) and encodes through `IMFSinkWriter` + `IMFDXGIDeviceManager` bound to the capture device's own `ID3D11Device` (with an upgraded `MediaTranscoder` fallback).
- **Encoding quality:** H.264 `High` profile with CABAC or HEVC `Main`, `PeakConstrainedVBR`, 2 s GOP, explicit **BT.709** input/output color tagging, and encoder warmup gating (`is_ready()` / `warm_up_with_frame()`) before anchoring the recording timeline.
- **Exact frame pacing on high-refresh panels:** Integer-rational `FramePacer` paired with `Custom(0.75 * vsync)` avoids Windows Graphics Capture's 48 Hz quantization bug when recording 60 fps on a 144 Hz display.
- **D3D11 Catmull-Rom GPU scaler:** Self-contained two-pass separable adaptive Catmull-Rom shader (`src/gpu_scale.rs`) for `480p`, `720p`, `1440p`, and `2160p` presets (zero CPU copies, CPU fallback retained via `fast_image_resize`).
- **Audio & controls:** WASAPI system audio + microphone capture with resampling/mixing, cursor toggle, countdown, global hotkeys (`F9` start/stop, `F10` pause/resume), INI settings persistence, and subtle bitrate-density (`bppf`) and dropped-frame readouts.

## Benchmarks (v2 → v3.2)

Measured on Windows 11 with **Intel Core i5-13420H**, **Intel UHD Graphics (1920×1080 @ 144 Hz)**, and **NVIDIA RTX 4050 Laptop GPU** using the automated `bench/` + `verify/` harness (`mpdecimate` for real unique content fps, full `ffmpeg -v error` decode on every recording).

> Before optimization (baseline), the 30 s high-motion 1080p144 stress test grew to **7.07 GB peak WS** and took **15.1 s** to finalize on stop. Bounding the queue + adding the zero-copy `SurfacePool` brought it down to ~310 MB / 0.23 s (v1/v2); v3.2 replaces `MediaTranscoder` with direct `IMFSinkWriter`, fixes WGC pacing, fixes Intel QSV's `QualityVsSpeed >= 67` TU cliff, and adds BT.709 tags.

| Run | Peak WS (MB) | Unique fps (`mpdecimate`) | Cap / Enc / Drop | Stop → Saved | Profile / Color / GOP | Decode err |
|---|---:|---:|---|---:|---|---:|
| `quiet-1080p144` (12 s) | 315.7 → **259.2** | 116.01 → **128.66** | 1467/1438/29 → **1566/1566/0** | 0.203 s → **0.195 s** | `Main`/untagged/0.89 s → **`High`/bt709 tv/2.0 s** | 0 |
| `stress-1080p144` (15 s) | 316.8 → **274.8** | 38.97 → **64.26** | 1376/602/774 → **988/988/0** | 0.420 s → **0.226 s** | `Main`/untagged/0.89 s → **`High`/bt709 tv/2.0 s** | 0 |
| `fps-60` (6 s) | 263.6 → **247.1** | 48.36 → **60.00** | 299/299/0 → **365/365/0** | 0.210 s → **0.196 s** | `Main`/untagged → **`High`/bt709 tv/2.0 s** | 0 |
| `fps-120` (6 s) | 274.2 → **255.9** | 87.70 → **109.78** | 580/580/0 → **672/672/0** | 0.208 s → **0.188 s** | `Main`/untagged → **`High`/bt709 tv/2.0 s** | 0 |
| `preset-720p-144` (6 s) | 268.3 → **233.0** | 104.91 → **129.08** | 645/645/0 → **785/785/0** | 0.396 s → **0.185 s** | `Main`/untagged → **`High`/bt709 tv/2.0 s** | 0 |
| `preset-1440p-60` (6 s) | 360.4 → **326.8** | 47.93 → **60.00** | 300/300/0 → **364/364/0** | 0.239 s → **0.187 s** | `Main`/untagged → **`High`/bt709 tv/2.0 s** | 0 |

Color accuracy on an asymmetric RGB corner pattern (pure red, green, blue, yellow):
- **Before (untagged):** `[232, 0, 1]` / `[19, 255, 8]` / `[2, 0, 243]` / `[251, 255, 10]`
- **After (`bt709 tv`):** **`[254, 0, 0]` / `[0, 254, 0]` / `[0, 0, 254]` / `[253, 253, 0]`**

Across all 12 v3.2 benchmark runs: `7,463` captured / `7,462` encoded / **`0` dropped frames** / **`0` pool drops** / **`0` audio drops** / **`0` decode errors**.

*Hardware note:* Tested primarily on a dual-GPU Intel UHD (144 Hz) + RTX 4050 laptop. AMD and discrete-only NVIDIA desktop paths have not been benchmarked yet.

## Build

Requires Windows 10/11 and the Rust nightly toolchain pinned in `rust-toolchain.toml`.

```powershell
cargo build --release
```

The binary is written to `target/release/screen_recorder.exe`. Recordings save to `%USERPROFILE%\Videos\Recorder` and settings to `%APPDATA%\Recorder\settings.ini`.

## Hotkeys

- `F9` — Start / stop recording
- `F10` — Pause / resume recording

## Layout

- `src/main.rs` — `gpui` desktop UI
- `src/recorder.rs` — capture loop, `FramePacer`, warmup gate, and scaler routing
- `src/gpu_scale.rs` — D3D11 two-pass Catmull-Rom GPU scaler
- `src/audio.rs` / `src/mic.rs` — WASAPI system audio and microphone mixing
- `src/settings.rs` — INI settings persistence
- `vendor/windows-capture/` — vendored and modified [`windows-capture`](https://github.com/NiiightmareXD/windows-capture) (adds `surface_pool.rs` and the `IMFSinkWriter` + `ICodecAPI` backend in `encoder.rs`)
- `bench/` & `verify/` — automated performance, color/orientation, and UI verification harnesses (requires Python + `psutil` + `ffmpeg`/`ffplay`/`ffprobe`)

## Credits & License

- Built on a modified copy of [`windows-capture`](https://github.com/NiiightmareXD/windows-capture) (MIT license preserved in `vendor/windows-capture/LICENCE`).
- Project code is licensed under the [MIT License](LICENSE).
