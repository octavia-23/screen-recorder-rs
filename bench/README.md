# Recorder bench harness

One command runs a full, configured recording session against a given exe and writes JSON.
Only `bench/**` is touched in the project; recordings are moved out of the owner's
`C:\Users\aksha\Videos\Recorder` into `C:\Users\aksha\.capy\work\recorder-perf\bench-recordings\<run>\`.

## Files

| file | role |
|---|---|
| `measure.py` | orchestrator: settings backup/write/restore, launch, F9 start/stop, 100 ms psutil sampling, stop->saved polling, artifact move, validity + last-frame analysis, `result.json` |
| `clockwin.py` | always-on-top borderless bench clock window (separate process, re-asserts topmost every 250 ms): big ms epoch clock text + 8 sync squares + 32 data squares |
| `clock_codec.py` | shared square-row layout: 8 sync squares (1,0,1,0,1,0,1,0) + bits 0..27 = epoch_ms & 0x0FFFFFFF (LSB first) + bits 28..31 = CRC-4/ITU |
| `clock_decode.py` | decodes the row from a frame image; tries normal then vertically flipped orientation; CRC rejects misreads; `--self-test` round-trips normal/flipped/scaled/corrupt cases |
| `hotkey.py` | global F9 via `SendInput` (`VK_F9=0x78`), keybd_event fallback |
| `video_probe.py` | ffprobe helpers: stream summary, saved criterion, `ffmpeg -v error -i f -f null -` decode check, last-frame extraction (ffprobe frame pts -> ffmpeg seek to last pts-0.75 s -> take highest numbered PNG) |

## Usage

Quiet desktop baseline (1080p / 144 / H264 / 25 Mbps / cursor / system audio / no mic, 20 s):

```
python bench/measure.py --exe C:/Users/aksha/.capy/work/recorder-perf/baseline/ScreenRecorder-baseline.exe \
    --run baseline-01 --duration 20 --resolution 1080p --fps 144 --bitrate 25 --codec H264 \
    --cursor true --system-audio true --microphone false --saved-timeout 180
```

High-motion stress scenario (borderless 1920x1080 looping testsrc2 60 fps clip via ffplay, muted,
memory guard 7000 MB; expects GB-scale RAM on the pre-optimization build):

```
python bench/measure.py --exe C:/Users/aksha/.capy/work/recorder-perf/baseline/ScreenRecorder-baseline.exe \
    --run stress-01 --duration 30 --resolution 1080p --fps 144 --bitrate 25 --codec H264 \
    --cursor true --system-audio true --microphone false --stress --saved-timeout 120 --max-app-ws-mb 7000
```

To measure the optimized build, change `--exe` to its path and use a new `--run` name (e.g. `opt-quiet-01`,
`opt-stress-01`). Results land in `bench/results/<run>/result.json`; the summary table is printed to stdout.

Options worth knowing: `--no-clock` (skip the clock window, overrun not measurable), `--no-decode-check`
(skip the ~20 s full-file ffmpeg decode), `--recordings-dir`, `--results-dir`, `--clock-x/--clock-y`,
`--file-appear-timeout`, `--start-timeout`, `--max-app-ws-mb` (default 8000), `--stress-clip`.
On failure, the settings backup is still restored and the run's own new recording is moved out of the
owner folder. Existing recordings are never touched (new files are matched against a pre-launch snapshot
of `C:\Users\aksha\Videos\Recorder`).

## What is measured

- **Process memory** every 100 ms (`samples.csv`): `WorkingSet64` (psutil `wset`) + peak, `PeakWorkingSet64`
  (`peak_wset`), `PrivateMemorySize64` (`private`, peak `peak_pagefile`), app CPU %, system CPU %,
  system available RAM, disk free. Reported: peak working set (primary), OS peak working set, peak private,
  working set at 5 s and at the late sample (20 s, or the last sample before Stop if the run was cut short),
  and their growth.
- **Capture start detection**: the baseline exe creates the `.mp4` before its encoder finishes initializing
  (~2.1-2.5 s) and only writes the first bytes when capture really starts. `measure.py` waits for
  file size > 0 (`capture_start_method = file_size_nonzero`). Under high-motion stress the baseline muxer
  can buffer without flushing for a long time, so a fallback detects capture start when app working set
  crosses 150 MB (`ws_growth_fallback`). The requested duration is counted from capture start; `t_stop`
  is taken immediately after the F9 `SendInput` returns.
- **Stop->Saved (s)**: poll the new mp4 every ~25 ms; criterion = ffprobe succeeds with expected codec,
  size, audio stream, `duration >= requested - 1.0 s`, `nb_frames > 0`, and file size unchanged for 2
  consecutive polls (re-checked after ffprobe). `stop_to_saved_s = t_saved - t_stop`. Also reported is
  `stop_to_file_mtime_s` (file mtime - t_stop), which is less biased by ffprobe spawn latency (~0.1 s).
- **Capture overrun (ms)**: `last_frame_clock_ms - stop_press_ms`, where `last_frame_clock_ms` is the
  decoded bench clock in the last video frame. Positive = the last captured frame shows a clock later than
  the Stop press.
- **Output validity**: ffprobe codec/width/height/avg_frame_rate/nb_frames/duration/audio + zero error
  lines from `ffmpeg -v error -i <file> -f null -`; `output_fps = nb_frames / duration`; file size.

## Result layout (`bench/results/<run>/`)

`result.json` (all numbers above + config, timings, environment, stream details), `samples.csv` (100 ms
samples), `saved_poll.csv` (size/ffprobe poll trace after Stop), `last_frame.png` (decoded last frame with
the clock window), `settings_backup.ini`, `app_stdout.log`, `app_stderr.log`, `clock_*.log`, `clock_ready.json`.

## Caveats

- Clock rendering staleness: measured against screen grabs, the rendered ms is 0-10 ms behind real time
  (tick interval 1 ms; a tk timer may occasionally fire late), so `capture_overrun_ms` carries a few ms of
  positive bias plus capture/encode latency.
- `stop_to_saved_s` (ffprobe) includes up to 2 polls of size stabilisation (50 ms) and one ffprobe spawn
  (~60-100 ms); use `stop_to_file_mtime_s` as the lower-bias cross-check.
- `capture overrun` measures the *last frame in the file*: the baseline blocks its capture thread on the
  handler mutex while finalizing, so overrun stays small (20-90 ms) even when Stop->Saved takes 14-16 s.
- Stress scenario: `ffplay -fs` (exclusive fullscreen) made the baseline never flush anything (0 bytes for
  20 s, 8.3 GB WS at ~34 s -> OOM), so the harness plays a **borderless 1920x1080 window at (0,0)** instead;
  the bench clock re-asserts topmost above it. The clip is generated once by `measure.py` if missing
  (`testsrc2=size=1920x1080:rate=60`, 10 s, libx264 ultrafast, 50 MB, looped silently).
- The 16 GB laptop runs out of RAM before a 30 s stress recording finishes on the baseline (~0.3 GB/s
  growth), so the harness aborts the recording (presses F9) when app working set exceeds `--max-app-ws-mb`
  (7000 MB was used for the baseline) and still measures finalize, overrun and validity. Such runs are
  reported with the actual `recorded_wall_s`.
- The quiet-desktop baseline does not trigger the unbounded-queue blow-up: with mostly static screen
  content (clock text only) the encoder keeps up at ~143-144 fps and WS stays ~1.0-1.1 GB. Both scenarios
  matter.
- GPU counters are not sampled (psutil only). System load is reported as app CPU %, system CPU % mean and
  min available RAM during recording.
- Requires python 3.14 (psutil, PIL), ffmpeg/ffprobe 9.1, ffplay on PATH; `clock_decode.py --self-test`
  validates the square codec.
