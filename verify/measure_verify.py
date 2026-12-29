"""Verification copy of bench/measure.py (verify/ lane).

Diff vs bench/measure.py:
  - stress ffplay command adds `-volume 0` alongside `-an` (belt-and-braces silence per CREW.md)
  - after launching the stress player, its real cmdline is read back via psutil and asserted
    to contain `-an` and `-volume 0` (result["stress"]["cmdline"], ["silent_ok"])
  - result["exe_sha256"] recorded for the tested exe
  - bench helper modules (clockwin.py / clock_decode / hotkey / video_probe) are imported from
    ../bench because this copy lives in verify/
Everything else is byte-identical to bench/measure.py.

Recorder bench: run one configured recording session against an exe and write JSON.

Example (primary baseline config):
  python bench/measure.py --exe C:/Users/aksha/.capy/work/recorder-perf/baseline/ScreenRecorder-baseline.exe \
      --run baseline-01 --duration 20 --resolution 1080p --fps 144 --bitrate 25 --codec H264 \
      --cursor true --system-audio true --microphone false

What it does:
  1. kills any running ScreenRecorder* process, backs up %APPDATA%\\Recorder\\settings.ini,
     writes the requested config (restored from backup at the end, even on failure)
  2. snapshots C:\\Users\\aksha\\Videos\\Recorder, launches the exe, shows an always-on-top
     bench clock window (big ms clock + 32-bit epoch-ms square row with sync + CRC4)
  3. presses F9, waits for the new Recording *.mp4 to appear (capture start), records for
     --duration s, presses F9 again (t_stop), then polls ffprobe every 25 ms until the new file
     passes the expected-streams + duration + stable-size criterion (t_saved)
  4. samples the app process memory every 100 ms (psutil): WorkingSet64, PeakWorkingSet64,
     PrivateMemorySize64 (peak pagefile), plus system CPU / available RAM
  5. kills the app, moves the recording into the recordings dir, checks output validity,
     extracts the last video frame and decodes the bench clock -> capture_overrun_ms
  6. writes <results-dir>/<run>/result.json (+ raw samples CSV, logs, last frame PNG)

Never touches existing files in C:\\Users\\aksha\\Videos\\Recorder: only the newly created
Recording *.mp4 is moved out (by name, matched against the pre-launch snapshot).
"""

import argparse
import csv
import datetime as dt
import hashlib
import json
import os
import shutil
import subprocess
import sys
import threading
import time

import psutil

HERE = os.path.dirname(os.path.abspath(__file__))
BENCH_DIR = os.path.join(os.path.dirname(HERE), "bench")
sys.path.insert(0, BENCH_DIR)
import clock_decode  # noqa: E402
import hotkey  # noqa: E402
import video_probe as vp  # noqa: E402

OUTPUT_DIR = r"C:\Users\aksha\Videos\Recorder"
SETTINGS_PATH = os.path.join(os.environ.get("APPDATA", r"C:\Users\aksha\AppData\Roaming"), "Recorder", "settings.ini")
DEFAULT_RESULTS_DIR = os.path.join(HERE, "results")
DEFAULT_RECORDINGS_DIR = r"C:\Users\aksha\.capy\work\recorder-perf\bench-recordings"
DEFAULT_STRESS_CLIP = r"C:\Users\aksha\.capy\work\recorder-perf\bench-scratch\stress-motion-1080p60-10s.mp4"


def ensure_stress_clip(path):
    if os.path.exists(path) and os.path.getsize(path) > 100000:
        return path
    os.makedirs(os.path.dirname(path), exist_ok=True)
    log("generating stress clip %s (testsrc2 1080p60, 10 s, 50 MB)" % path)
    p = subprocess.run(["ffmpeg", "-y", "-v", "error", "-f", "lavfi", "-i",
                        "testsrc2=size=1920x1080:rate=60", "-t", "10", "-c:v", "libx264",
                        "-preset", "ultrafast", "-crf", "16", "-pix_fmt", "yuv420p", "-g", "60", path],
                       capture_output=True, text=True, timeout=180)
    if p.returncode != 0:
        raise RuntimeError("failed to generate stress clip: %s" % p.stderr[-300:])
    return path


def stop_process_tree(p):
    if p is None:
        return
    try:
        if p.poll() is None:
            p.terminate()
            try:
                p.wait(3)
            except subprocess.TimeoutExpired:
                p.kill()
                p.wait(2)
    except Exception:
        try:
            p.kill()
        except Exception:
            pass


def log(msg):
    print("[%s] %s" % (dt.datetime.now().strftime("%H:%M:%S.%f")[:-3], msg), flush=True)


def b2s(v):
    return "true" if v else "false"


def s2b(v):
    if isinstance(v, bool):
        return v
    return str(v).strip().lower() in ("1", "true", "yes", "on")


def find_recorder_processes():
    out = []
    for p in psutil.process_iter(["pid", "name", "exe", "create_time"]):
        try:
            name = (p.info.get("name") or "").lower()
            if name.startswith("screenrecorder"):
                out.append(p)
        except Exception:
            pass
    return out


def kill_existing_recorders(verbose=True):
    killed = []
    for p in find_recorder_processes():
        try:
            name = p.name()
            pid = p.pid
            p.terminate()
            try:
                p.wait(3)
            except psutil.TimeoutExpired:
                p.kill()
                p.wait(2)
            killed.append({"pid": pid, "name": name})
        except psutil.NoSuchProcess:
            pass
        except Exception as e:
            log("warning: could not kill pid %s: %s" % (p.pid, e))
    if verbose and killed:
        log("killed pre-existing recorder processes: %s" % killed)
    return killed


def wait_for_window(title, timeout=20.0):
    """Wait until a visible top-level window with this title exists (ctypes EnumWindows)."""
    import ctypes
    from ctypes import wintypes
    user32 = ctypes.windll.user32
    found = {"t": None}

    def cb(hwnd, lparam):
        if user32.IsWindowVisible(hwnd):
            n = user32.GetWindowTextLengthW(hwnd)
            if n > 0:
                buf = ctypes.create_unicode_buffer(n + 1)
                user32.GetWindowTextW(hwnd, buf, n + 1)
                if buf.value == title or title in buf.value:
                    found["t"] = time.time()
                    return False
        return True

    WNDENUMPROC = ctypes.WINFUNCTYPE(ctypes.c_bool, wintypes.HWND, wintypes.LPARAM)
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        found["t"] = None
        user32.EnumWindows(WNDENUMPROC(cb), 0)
        if found["t"]:
            return True
        time.sleep(0.05)
    return False


class Sampler(threading.Thread):
    def __init__(self, proc, csv_path, interval=0.1):
        super().__init__(daemon=True)
        self.proc = proc
        self.csv_path = csv_path
        self.interval = interval
        self.stop_event = threading.Event()
        self.rows = []
        self.t_first_wall = None
        self.t_last_wall = None
        self.error = None
        self.cpu_psutil = psutil.cpu_percent(interval=None)

    def run(self):
        fields = ["t_wall", "t_mono", "ws_mb", "peak_ws_mb", "private_mb", "peak_private_mb",
                  "rss_mb", "cpu_proc_pct", "sys_cpu_pct", "sys_avail_mb", "disk_free_gb"]
        try:
            f = open(self.csv_path, "w", newline="", encoding="utf-8")
            w = csv.DictWriter(f, fieldnames=fields)
            w.writeheader()
        except Exception as e:
            self.error = "csv: %s" % e
            return
        with f:
            while not self.stop_event.is_set():
                t0 = time.monotonic()
                try:
                    if not self.proc.is_running():
                        break
                    mi = self.proc.memory_info()
                    cpu_proc = self.proc.cpu_percent(interval=None)
                    vm = psutil.virtual_memory()
                    du = psutil.disk_usage("C:\\")
                    row = {
                        "t_wall": round(time.time(), 6),
                        "t_mono": round(t0, 6),
                        "ws_mb": round(getattr(mi, "wset", getattr(mi, "rss", 0)) / 1048576.0, 3),
                        "peak_ws_mb": round(getattr(mi, "peak_wset", getattr(mi, "rss", 0)) / 1048576.0, 3),
                        "private_mb": round(getattr(mi, "private", getattr(mi, "pagefile", 0)) / 1048576.0, 3),
                        "peak_private_mb": round(getattr(mi, "peak_pagefile", getattr(mi, "private", 0)) / 1048576.0, 3),
                        "rss_mb": round(getattr(mi, "rss", 0) / 1048576.0, 3),
                        "cpu_proc_pct": round(cpu_proc, 2),
                        "sys_cpu_pct": round(self.cpu_psutil, 2),
                        "sys_avail_mb": round(vm.available / 1048576.0, 1),
                        "disk_free_gb": round(du.free / 1073741824.0, 2),
                    }
                except psutil.NoSuchProcess:
                    break
                except Exception as e:
                    self.error = "%s" % e
                    break
                self.cpu_psutil = psutil.cpu_percent(interval=None)
                self.rows.append(row)
                if self.t_first_wall is None:
                    self.t_first_wall = row["t_wall"]
                self.t_last_wall = row["t_wall"]
                try:
                    w.writerow(row)
                    f.flush()
                except Exception:
                    pass
                elapsed = time.monotonic() - t0
                self.stop_event.wait(max(0.0, self.interval - elapsed))


def sample_near(rows, target_wall, tol=0.35):
    best = None
    for r in rows:
        d = abs(r["t_wall"] - target_wall)
        if best is None or d < best[0]:
            best = (d, r)
    if best is None or best[0] > tol:
        return None
    return best[1]


def write_settings(path, cfg, backup_path):
    if os.path.exists(path):
        shutil.copy2(path, backup_path)
    d = os.path.dirname(path)
    os.makedirs(d, exist_ok=True)
    lines = [
        "resolution=%s" % cfg["resolution"],
        "fps=%d" % cfg["fps"],
        "bitrate=%d" % cfg["bitrate"],
        "codec=%s" % cfg["codec"].upper(),
        "show_cursor=%s" % b2s(cfg["show_cursor"]),
        "system_audio=%s" % b2s(cfg["system_audio"]),
        "microphone=%s" % b2s(cfg["microphone"]),
    ]
    with open(path, "w", encoding="utf-8", newline="\n") as f:
        f.write("\n".join(lines) + "\n")


def restore_settings(path, backup_path):
    if os.path.exists(backup_path):
        shutil.copy2(backup_path, path)
        return True
    return False


def list_output_dir():
    try:
        return {n: os.path.getsize(os.path.join(OUTPUT_DIR, n)) for n in os.listdir(OUTPUT_DIR)}
    except Exception:
        return {}


def main():
    ap = argparse.ArgumentParser(description="Run one recorder bench session.")
    ap.add_argument("--exe", required=True)
    ap.add_argument("--run", required=True, help="run name (results/<run>/ and recordings dir)")
    ap.add_argument("--duration", type=float, default=20.0)
    ap.add_argument("--resolution", default="1080p")
    ap.add_argument("--fps", type=int, default=144)
    ap.add_argument("--bitrate", type=int, default=25)
    ap.add_argument("--codec", default="H264")
    ap.add_argument("--cursor", default="true")
    ap.add_argument("--system-audio", default="true")
    ap.add_argument("--microphone", default="false")
    ap.add_argument("--results-dir", default=DEFAULT_RESULTS_DIR)
    ap.add_argument("--recordings-dir", default=DEFAULT_RECORDINGS_DIR)
    ap.add_argument("--no-clock", action="store_true", help="skip the bench clock window (overrun not measurable)")
    ap.add_argument("--clock-x", type=int, default=30)
    ap.add_argument("--clock-y", type=int, default=30)
    ap.add_argument("--saved-timeout", type=float, default=180.0)
    ap.add_argument("--start-timeout", type=float, default=20.0)
    ap.add_argument("--file-appear-timeout", type=float, default=20.0)
    ap.add_argument("--app-launch-wait", type=float, default=0.0, help="extra wait after the Recorder window appears")
    ap.add_argument("--no-decode-check", action="store_true", help="skip the full ffmpeg null decode check")
    ap.add_argument("--no-last-frame", action="store_true")
    ap.add_argument("--stress", action="store_true",
                    help="play a full-screen high-motion clip (ffplay -fs, looping) during the recording")
    ap.add_argument("--stress-clip", default=DEFAULT_STRESS_CLIP)
    ap.add_argument("--max-app-ws-mb", type=float, default=8000.0,
                    help="abort the recording (press F9) if app working set exceeds this (protects the 16 GB laptop)")
    ap.add_argument("--snapshot-only", action="store_true", help="just print environment facts and exit")
    args = ap.parse_args()

    cfg = {
        "exe": os.path.abspath(args.exe),
        "run": args.run,
        "duration_s": args.duration,
        "resolution": args.resolution,
        "fps": args.fps,
        "bitrate": args.bitrate,
        "codec": args.codec.upper(),
        "show_cursor": s2b(args.cursor),
        "system_audio": s2b(args.system_audio),
        "microphone": s2b(args.microphone),
        "monitor_w": 1920,
        "monitor_h": 1080,
    }

    results_dir = os.path.join(args.results_dir, args.run)
    os.makedirs(results_dir, exist_ok=True)
    result = {
        "run": args.run,
        "started_utc": dt.datetime.now(dt.timezone.utc).isoformat(),
        "host": os.environ.get("COMPUTERNAME"),
        "config": cfg,
        "clock_enabled": not args.no_clock,
        "ok": False,
        "errors": [],
    }
    result_path = os.path.join(results_dir, "result.json")
    settings_backup = os.path.join(results_dir, "settings_backup.ini")
    sample_csv = os.path.join(results_dir, "samples.csv")
    saved_poll_csv = os.path.join(results_dir, "saved_poll.csv")
    clock_proc = None
    stress_proc = None
    clock_geo = None
    app = None
    sampler = None
    rec_file = None
    rec_moved = False
    t_start_wall = t_stop_wall = None
    poll_rows = []
    settings_written = False

    try:
        if not os.path.exists(cfg["exe"]):
            raise RuntimeError("exe not found: %s" % cfg["exe"])

        # environment snapshot
        vm = psutil.virtual_memory()
        with open(cfg["exe"], "rb") as _ef:
            _sha = hashlib.sha256(_ef.read()).hexdigest()
        result["exe_sha256"] = _sha
        result["environment"] = {
            "cpu_count": psutil.cpu_count(logical=True),
            "total_ram_gb": round(vm.total / 1073741824.0, 2),
            "avail_ram_gb_before": round(vm.available / 1073741824.0, 2),
            "free_disk_gb_before": round(psutil.disk_usage("C:\\").free / 1073741824.0, 2),
            "python": sys.version.split()[0],
            "exe_size": os.path.getsize(cfg["exe"]),
            "exe_sha256": _sha,
        }
        if args.snapshot_only:
            result["ok"] = True
            print(json.dumps(result["environment"], indent=2))
            return

        result["pre_killed"] = kill_existing_recorders()

        before = list_output_dir()
        result["output_dir_before"] = before
        log("output dir before: %s" % {k: v for k, v in before.items()})

        # settings
        write_settings(SETTINGS_PATH, cfg, settings_backup)
        settings_written = True
        with open(SETTINGS_PATH, "r", encoding="utf-8") as f:
            result["settings_written"] = f.read()
        log("settings.ini backed up -> %s, written config %s/%s/%s/%s" % (
            settings_backup, cfg["resolution"], cfg["fps"], cfg["bitrate"], cfg["codec"]))

        # clock window
        if not args.no_clock:
            ready_file = os.path.join(results_dir, "clock_ready.json")
            if os.path.exists(ready_file):
                os.remove(ready_file)
            cstdout = open(os.path.join(results_dir, "clock_stdout.log"), "w", encoding="utf-8")
            cstderr = open(os.path.join(results_dir, "clock_stderr.log"), "w", encoding="utf-8")
            clock_proc = subprocess.Popen(
                [sys.executable, os.path.join(BENCH_DIR, "clockwin.py"), "--ready-file", ready_file,
                 "--x", str(args.clock_x), "--y", str(args.clock_y)],
                stdout=cstdout, stderr=cstderr)
            t_wait = time.monotonic() + 8.0
            while not os.path.exists(ready_file) and time.monotonic() < t_wait:
                if clock_proc.poll() is not None:
                    break
                time.sleep(0.02)
            if not os.path.exists(ready_file):
                raise RuntimeError("clock window failed to become ready (see clock_stderr.log)")
            with open(ready_file, "r", encoding="utf-8") as f:
                clock_geo = json.load(f)
            result["clock_geometry"] = clock_geo
            log("clock window ready: x=%s y=%s %sx%s" % (clock_geo["win_x"], clock_geo["win_y"],
                                                        clock_geo["win_w"], clock_geo["win_h"]))
            time.sleep(0.25)

        # launch app
        app_out = open(os.path.join(results_dir, "app_stdout.log"), "w", encoding="utf-8")
        app_err = open(os.path.join(results_dir, "app_stderr.log"), "w", encoding="utf-8")
        t_launch = time.time()
        app = subprocess.Popen([cfg["exe"]], cwd=os.path.dirname(cfg["exe"]), stdout=app_out, stderr=app_err)
        result["app_pid"] = app.pid
        got_window = wait_for_window("Recorder", timeout=args.start_timeout)
        result["window_seen"] = got_window
        result["t_launch_wall"] = t_launch
        if not got_window:
            raise RuntimeError("Recorder window did not appear within %.1fs" % args.start_timeout)
        log("Recorder window up (pid %d)" % app.pid)
        if args.app_launch_wait > 0:
            time.sleep(args.app_launch_wait)
        time.sleep(0.35)

        # optional full-screen high-motion stress content (ffplay loop, fullscreen, muted)
        if args.stress:
            clip = ensure_stress_clip(args.stress_clip)
            # borderless 1920x1080 window at (0,0): covers the whole primary screen without
            # SDL exclusive-fullscreen mode switches. The bench clock stays topmost above it.
            stress_cmd = ["ffplay", "-noborder", "-left", "0", "-top", "0", "-x", "1920", "-y", "1080",
                          "-loop", "0", "-an", "-volume", "0", "-loglevel", "error", clip]
            stress_proc = subprocess.Popen(stress_cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            seen = wait_for_window(os.path.basename(clip), timeout=8.0)
            try:
                actual_cmd = psutil.Process(stress_proc.pid).cmdline()
            except Exception as e:
                actual_cmd = []
                log("warning: could not read stress player cmdline: %s" % e)
            silent_ok = ("-an" in actual_cmd) and ("-volume" in actual_cmd)
            if silent_ok:
                vi = actual_cmd.index("-volume")
                silent_ok = vi + 1 < len(actual_cmd) and actual_cmd[vi + 1] == "0"
            result["stress"] = {"enabled": True, "clip": clip, "player": " ".join(stress_cmd[:11]),
                                "window_seen": seen, "pid": stress_proc.pid,
                                "cmdline": actual_cmd, "silent_ok": silent_ok}
            if not silent_ok:
                raise RuntimeError("stress player is not muted: %s" % actual_cmd)
            log("stress player up (window seen: %s), cmdline silent_ok=%s: %s" % (seen, silent_ok, " ".join(actual_cmd)))
            time.sleep(0.8)
        else:
            result["stress"] = {"enabled": False}

        # sampler
        ps_proc = psutil.Process(app.pid)
        sampler = Sampler(ps_proc, sample_csv, 0.1)
        sampler.start()

        # start recording: F9, then wait for the new mp4
        t_start_press, _ = hotkey.press_f9()
        result["t_start_press_wall"] = t_start_press
        log("F9 start pressed")
        deadline = time.monotonic() + args.file_appear_timeout
        new_name = None
        while time.monotonic() < deadline:
            cur = list_output_dir()
            new = [n for n in cur if n not in before]
            if new:
                new_name = new[0]
                break
            time.sleep(0.01)
        if not new_name:
            raise RuntimeError("no new output file appeared within %.1fs" % args.file_appear_timeout)
        t_file_appear = time.time()
        result["t_file_appear_wall"] = t_file_appear
        result["startup_s"] = round(t_file_appear - t_start_press, 3)
        result["output_name"] = new_name
        rec_file = os.path.join(OUTPUT_DIR, new_name)
        log("output file %s appeared %.2fs after F9; waiting for first bytes (encoder init)"
            % (new_name, t_file_appear - t_start_press))

        # The baseline encoder creates the file before PrepareMediaStreamSourceTranscodeAsync and
        # only writes the first bytes when capture really starts; wait for size > 0.
        # Fallback: under heavy screen motion the baseline muxer may not flush anything for a long
        # time while the unbounded frame queue grows -> detect capture start from app WS growth.
        t_cap_deadline = time.monotonic() + 20.0
        t_cap_start = None
        cap_method = None
        t_ws_cross = None
        ps_sniff = psutil.Process(app.pid)
        while time.monotonic() < t_cap_deadline:
            try:
                if os.path.getsize(rec_file) > 0:
                    t_cap_start = time.time()
                    cap_method = "file_size_nonzero"
                    break
            except OSError:
                pass
            if t_ws_cross is None:
                try:
                    if ps_sniff.memory_info().wset > 150 * 1048576:
                        t_ws_cross = time.time()
                except Exception:
                    pass
            elif time.time() - t_ws_cross > 2.0:
                t_cap_start = t_ws_cross
                cap_method = "ws_growth_fallback"
                break
            time.sleep(0.02)
        if t_cap_start is None:
            raise RuntimeError("could not detect capture start (file stayed 0 bytes and WS never rose) within 20s")
        result["t_capture_start_wall"] = t_cap_start
        result["capture_start_method"] = cap_method
        result["encoder_init_s"] = round(t_cap_start - t_file_appear, 3)
        result["startup_to_capture_s"] = round(t_cap_start - t_start_press, 3)
        log("capture really started (%s) %.2fs after file appeared; recording for %.1fs"
            % (cap_method, t_cap_start - t_file_appear, args.duration))

        # record for duration from capture start, then F9 stop
        target = time.monotonic() + args.duration
        aborted_early = None
        while True:
            rem = target - time.monotonic()
            if rem <= 0:
                break
            if app.poll() is not None:
                aborted_early = "app process exited during recording (exit %s)" % app.returncode
                break
            try:
                ws_mb = ps_sniff.memory_info().wset / 1048576.0
                if ws_mb > args.max_app_ws_mb:
                    aborted_early = "app working set %.0f MB exceeded --max-app-ws-mb %.0f" % (ws_mb, args.max_app_ws_mb)
                    break
            except psutil.NoSuchProcess:
                aborted_early = "app process exited during recording"
                break
            time.sleep(min(rem, 0.05))
        t_stop_before = time.time()
        if aborted_early is not None:
            result["aborted_early"] = aborted_early
            log("ABORT EARLY: %s" % aborted_early)
        if app.poll() is None:
            t_stop_press, _ = hotkey.press_f9()
        else:
            t_stop_press = time.time()
            result["errors"].append("app was not running at stop time")
        t_stop_wall = t_stop_before
        result["t_stop_press_wall"] = t_stop_press
        result["t_stop_before_wall"] = t_stop_before
        result["recorded_wall_s"] = round(t_stop_press - t_cap_start, 4)
        log("F9 stop pressed (recorded %.3fs after capture start)" % (t_stop_press - t_cap_start))

        # stop -> saved: poll ffprobe every ~25 ms
        min_dur = (result["recorded_wall_s"] if result.get("aborted_early") else args.duration) - 1.0
        prev_size = -1
        stable = 0
        t_saved = None
        saved_info = None
        t_size_first_stable = None
        t_poll0 = time.monotonic()
        deadline = t_poll0 + args.saved_timeout
        last_reason = "not polled"
        t_app_dead = None
        while time.monotonic() < deadline:
            it0 = time.monotonic()
            if app is not None and app.poll() is not None:
                if t_app_dead is None:
                    t_app_dead = time.monotonic()
                elif time.monotonic() - t_app_dead > 5.0:
                    last_reason = "app process exited before the file was finalized"
                    break
            try:
                size = os.path.getsize(rec_file)
            except OSError:
                size = -1
            if size > 0 and size == prev_size:
                stable += 1
                if stable == 1:
                    t_size_first_stable = time.time()
            else:
                stable = 0
                t_size_first_stable = None
            prev_size = size
            ok = False
            reason = "unstable size"
            if stable >= 2:
                info = vp.ffprobe_json(rec_file, timeout=3)
                ok, reason = vp.saved_criterion(info, cfg, min_dur)
                if ok:
                    try:
                        size_after = os.path.getsize(rec_file)
                    except OSError:
                        size_after = -1
                    if size_after != size:
                        ok = False
                        reason = "size changed during ffprobe"
                if ok:
                    t_saved = time.time()
                    saved_info = info
                    last_reason = reason
                    break
                last_reason = reason
            poll_rows.append({"t_rel_stop": round(time.time() - t_stop_press, 4), "size": size,
                              "stable": stable, "ffprobe_ok": 1 if (stable >= 2 and ok) else 0,
                              "reason": reason})
            elapsed = time.monotonic() - it0
            if elapsed < 0.025:
                time.sleep(0.025 - elapsed)
        with open(saved_poll_csv, "w", newline="", encoding="utf-8") as f:
            w = csv.DictWriter(f, fieldnames=["t_rel_stop", "size", "stable", "ffprobe_ok", "reason"])
            w.writeheader()
            w.writerows(poll_rows)
        st = os.stat(rec_file)
        if t_saved is None:
            result["errors"].append("Stop->Saved criterion not met within %.1fs (last: %s)" % (args.saved_timeout, last_reason))
            result["finalize"] = {"saved": False, "reason": last_reason, "polls": len(poll_rows),
                                  "final_size": st.st_size, "finalize_timeout_s": args.saved_timeout}
            log("NOT SAVED within %.1fs: %s (final size %d bytes)" % (args.saved_timeout, last_reason, st.st_size))
        else:
            result["finalize"] = {
                "saved": True,
                "t_saved_wall": t_saved,
                "stop_to_saved_s": round(t_saved - t_stop_press, 3),
                "stop_to_saved_from_t_stop_before_s": round(t_saved - t_stop_before, 3),
                "file_mtime_wall": st.st_mtime,
                "stop_to_file_mtime_s": round(st.st_mtime - t_stop_press, 3),
                "size_first_stable_wall": t_size_first_stable,
                "size_first_stable_rel_stop_s": (round(t_size_first_stable - t_stop_press, 3) if t_size_first_stable else None),
                "polls": len(poll_rows),
                "final_size": st.st_size,
            }
            log("saved: stop->saved ffprobe %.3fs (file mtime delta %.3fs)" % (
                t_saved - t_stop_press, st.st_mtime - t_stop_press))

        # stop the app
        try:
            app.terminate()
            try:
                app.wait(5)
            except subprocess.TimeoutExpired:
                app.kill()
                app.wait(3)
        except Exception as e:
            result["errors"].append("app terminate: %s" % e)
        sampler.stop_event.set()
        sampler.join(timeout=3)
        if stress_proc is not None:
            stop_process_tree(stress_proc)
            stress_proc = None
            log("stress player stopped")
        if clock_proc is not None:
            try:
                clock_proc.terminate()
                clock_proc.wait(3)
            except Exception:
                try:
                    clock_proc.kill()
                except Exception:
                    pass
            clock_proc = None

        # move recording out of the owner's folder
        run_rec_dir = os.path.join(args.recordings_dir, args.run)
        os.makedirs(run_rec_dir, exist_ok=True)
        dst = os.path.join(run_rec_dir, os.path.basename(rec_file))
        if os.path.exists(dst):
            os.remove(dst)
        shutil.move(rec_file, dst)
        rec_file = dst
        rec_moved = True
        result["recording_path"] = dst
        log("recording moved -> %s" % dst)

        # analysis
        info = vp.ffprobe_json(dst, timeout=10)
        summary = vp.stream_summary(info)
        result["streams"] = summary
        v = (summary or {}).get("video") or {}
        dur = (summary or {}).get("format", {}).get("duration")
        nb = v.get("nb_frames")
        result["output"] = {
            "codec": v.get("codec_name"),
            "width": v.get("width"),
            "height": v.get("height"),
            "avg_frame_rate": v.get("avg_frame_rate"),
            "r_frame_rate": v.get("r_frame_rate"),
            "nb_frames": nb,
            "duration_s": dur,
            "output_fps": round(nb / dur, 3) if (nb and dur) else None,
            "audio": (summary or {}).get("audio"),
            "size_bytes": os.path.getsize(dst),
            "size_mb": round(os.path.getsize(dst) / 1048576.0, 2),
        }
        if not args.no_decode_check:
            dc = vp.decode_check(dst)
            result["decode_check"] = {"ok": dc["ok"], "rc": dc["rc"], "error_count": dc["error_count"],
                                      "error_lines": dc["error_lines"][:10]}
            log("decode check: ok=%s errors=%d" % (dc["ok"], dc["error_count"]))
        else:
            result["decode_check"] = None

        if not args.no_last_frame:
            last_png = os.path.join(results_dir, "last_frame.png")
            lf = vp.extract_last_frame(dst, last_png)
            result["last_frame"] = {k: v for k, v in lf.items() if k != "last_frame_image"}
            if lf.get("ok") and clock_geo is not None:
                dec = clock_decode.decode_file(last_png, clock_geo, int(t_stop_press * 1000))
                result["last_frame"]["clock_decode"] = {
                    "ok": dec["ok"], "clock_ms": dec["clock_ms"], "orientation": dec["orientation"],
                    "crc_ok": dec["crc_ok"],
                    "attempts": [{"orientation": a["orientation"], "ok": a["ok"], "reason": a["reason"]} for a in dec["attempts"]],
                }
                if dec["ok"]:
                    overrun = dec["clock_ms"] - int(t_stop_press * 1000)
                    result["last_frame"]["last_frame_clock_ms"] = dec["clock_ms"]
                    result["last_frame"]["capture_overrun_ms"] = overrun
                    result["last_frame"]["clock_vs_stop_before_ms"] = dec["clock_ms"] - int(t_stop_before * 1000)
                    log("last frame clock=%d -> capture overrun %+d ms (%s orientation)" % (
                        dec["clock_ms"], overrun, dec["orientation"]))
            elif lf.get("ok"):
                result["last_frame"]["clock_decode"] = None
            log("last frame: ok=%s count=%s pts=%s" % (lf.get("ok"), lf.get("frame_count"), lf.get("last_frame_pts")))

        # aggregate process memory samples
        rows = sampler.rows if sampler else []
        result["sampling"] = {"rows": len(rows), "error": sampler.error if sampler else None}
        if rows:
            peak_ws = max(rows, key=lambda r: r["ws_mb"])
            peak_priv = max(rows, key=lambda r: r["private_mb"])
            os_peak_ws = max(r["peak_ws_mb"] for r in rows)
            os_peak_priv = max(r["peak_private_mb"] for r in rows)
            t_cap = result.get("t_capture_start_wall", t_file_appear)
            s5 = sample_near(rows, t_cap + 5.0)
            s20 = sample_near(rows, min(t_cap + 20.0, t_stop_wall))
            s_end = sample_near(rows, t_stop_wall)
            result["memory"] = {
                "peak_working_set_mb": peak_ws["ws_mb"],
                "peak_working_set_at_s_recording": round(peak_ws["t_wall"] - t_cap, 2),
                "os_peak_working_set_mb": round(os_peak_ws, 3),
                "peak_private_mb": peak_priv["private_mb"],
                "os_peak_private_mb": round(os_peak_priv, 3),
                "rss_peak_mb": max(r["rss_mb"] for r in rows),
                "ws_at_5s_mb": s5["ws_mb"] if s5 else None,
                "ws_at_20s_mb": s20["ws_mb"] if s20 else None,
                "ws_5s_sample_at_s": round(s5["t_wall"] - t_cap, 2) if s5 else None,
                "ws_late_sample_at_s": round(s20["t_wall"] - t_cap, 2) if s20 else None,
                "ws_at_stop_mb": s_end["ws_mb"] if s_end else None,
                "ws_growth_5s_to_20s_mb": (round(s20["ws_mb"] - s5["ws_mb"], 1) if (s5 and s20) else None),
                "private_at_5s_mb": s5["private_mb"] if s5 else None,
                "private_at_20s_mb": s20["private_mb"] if s20 else None,
            }
            cpu_rows = [r for r in rows if r["cpu_proc_pct"] is not None]
            result["system_load"] = {
                "app_cpu_pct_median": sorted(r["cpu_proc_pct"] for r in cpu_rows)[len(cpu_rows) // 2] if cpu_rows else None,
                "app_cpu_pct_mean": round(sum(r["cpu_proc_pct"] for r in cpu_rows) / len(cpu_rows), 1) if cpu_rows else None,
                "sys_cpu_pct_mean": round(sum(r["sys_cpu_pct"] for r in cpu_rows) / len(cpu_rows), 1) if cpu_rows else None,
                "sys_avail_mb_min": min(r["sys_avail_mb"] for r in rows),
                "sys_avail_mb_median": sorted(r["sys_avail_mb"] for r in rows)[len(rows) // 2],
            }
            log("memory: peak WS %.1f MB (OS peak %.1f MB), peak private %.1f MB, growth 5s->20s %s MB" % (
                result["memory"]["peak_working_set_mb"], result["memory"]["os_peak_working_set_mb"],
                result["memory"]["peak_private_mb"], result["memory"]["ws_growth_5s_to_20s_mb"]))
        saved_ok = bool((result.get("finalize") or {}).get("saved"))
        decode_ok = (result.get("decode_check") or {}).get("ok", True)
        result["ok"] = bool(saved_ok and decode_ok)

    except Exception as e:
        import traceback
        result["errors"].append("%s: %s" % (type(e).__name__, e))
        result["traceback"] = traceback.format_exc()
        log("ERROR: %s" % e)
    finally:
        if app is not None:
            try:
                if app.poll() is None:
                    app.terminate()
                    try:
                        app.wait(5)
                    except subprocess.TimeoutExpired:
                        app.kill()
                        app.wait(3)
            except Exception:
                pass
        if sampler is not None:
            sampler.stop_event.set()
            try:
                sampler.join(timeout=2)
            except Exception:
                pass
        stop_process_tree(stress_proc)
        stress_proc = None
        if clock_proc is not None:
            try:
                clock_proc.terminate()
                clock_proc.wait(3)
            except Exception:
                try:
                    clock_proc.kill()
                except Exception:
                    pass
        # any leftover recorder from our run
        for p in find_recorder_processes():
            try:
                if p.pid == result.get("app_pid") or "baseline" in (p.name() or "").lower():
                    p.terminate()
                    try:
                        p.wait(3)
                    except psutil.TimeoutExpired:
                        p.kill()
            except Exception:
                pass
        if settings_written:
            restored = restore_settings(SETTINGS_PATH, settings_backup)
            result["settings_restored"] = restored
            log("settings.ini restored: %s" % restored)
        # if the run died before moving the recording, move our own new file out of the owner folder
        if not rec_moved and "output_name" in result:
            src = os.path.join(OUTPUT_DIR, result["output_name"])
            if os.path.exists(src):
                run_rec_dir = os.path.join(args.recordings_dir, args.run)
                os.makedirs(run_rec_dir, exist_ok=True)
                dst = os.path.join(run_rec_dir, result["output_name"])
                try:
                    shutil.move(src, dst)
                    result["recording_path"] = dst
                    log("moved unfinished/failed-run recording -> %s" % dst)
                except Exception as e:
                    result["errors"].append("move recording: %s" % e)
        result["finished_utc"] = dt.datetime.now(dt.timezone.utc).isoformat()
        with open(result_path, "w", encoding="utf-8") as f:
            json.dump(result, f, indent=2)
        print_summary(result)

    sys.exit(0 if result.get("ok") else 1)


def print_summary(r):
    print("=" * 78)
    print("run: %s   ok: %s   exe: %s" % (r["run"], r["ok"], r["config"]["exe"]))
    if not r["ok"]:
        for e in r.get("errors", []):
            print("  ERROR:", e)
    else:
        m = r.get("memory", {})
        o = r.get("output", {})
        f = r.get("finalize", {})
        lf = r.get("last_frame", {})
        dc = r.get("decode_check") or {}
        rows = [
            ("peak working set (MB)", m.get("peak_working_set_mb")),
            ("OS peak working set (MB)", m.get("os_peak_working_set_mb")),
            ("peak private (MB)", m.get("peak_private_mb")),
            ("WS @5s -> @20s (MB)", "%s -> %s (growth %s)" % (m.get("ws_at_5s_mb"), m.get("ws_at_20s_mb"), m.get("ws_growth_5s_to_20s_mb"))),
            ("stop->saved ffprobe (s)", f.get("stop_to_saved_s")),
            ("stop->saved file mtime (s)", f.get("stop_to_file_mtime_s")),
            ("capture overrun (ms)", lf.get("capture_overrun_ms")),
            ("last frame clock ms", lf.get("last_frame_clock_ms")),
            ("output fps (nb/dur)", o.get("output_fps")),
            ("duration (s)", o.get("duration_s")),
            ("frames", o.get("nb_frames")),
            ("size (MB)", o.get("size_mb")),
            ("codec/size/rate", "%s %sx%s %s" % (o.get("codec"), o.get("width"), o.get("height"), o.get("avg_frame_rate"))),
            ("audio", o.get("audio")),
            ("ffmpeg decode errors", dc.get("error_count") if dc else "skipped"),
        ]
        for k, v in rows:
            print("  %-28s %s" % (k + ":", v))
    print("=" * 78)


if __name__ == "__main__":
    main()
