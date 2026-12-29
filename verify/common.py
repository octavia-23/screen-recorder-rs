"""Shared helpers for the independent v1 verification scripts (verify/ lane)."""

import hashlib
import json
import os
import shutil
import subprocess
import sys
import time

import psutil

HERE = os.path.dirname(os.path.abspath(__file__))
PROJ = os.path.dirname(HERE)
BENCH = os.path.join(PROJ, "bench")
WORK = os.environ.get("RECORDER_VERIFY_WORK", os.path.join(HERE, "results", "work"))
SCRATCH = os.path.join(WORK, "verify-scratch")
RESULTS_DIR = os.path.join(HERE, "results")
RECORDINGS_DIR = os.path.join(WORK, "verify-recordings")
ARTIFACTS = os.path.join(WORK, "artifacts")

EXE_V1 = os.environ.get("RECORDER_TEST_EXE", os.path.join(PROJ, "target", "release", "screen_recorder.exe"))
DESKTOP_EXE = os.environ.get("RECORDER_DESKTOP_EXE", EXE_V1)
V1_SHA256 = os.environ.get("RECORDER_EXPECTED_SHA256", "")
OUTPUT_DIR = os.path.join(os.path.expanduser("~"), "Videos", "Recorder")
SETTINGS_PATH = os.path.join(os.environ.get("APPDATA", os.path.join(os.path.expanduser("~"), "AppData", "Roaming")), "Recorder", "settings.ini")
ORIG_SETTINGS_BACKUP = os.path.join(RESULTS_DIR, "settings_backup_orig.ini")

sys.path.insert(0, BENCH)
import clock_decode  # noqa: E402
import hotkey  # noqa: E402
import video_probe as vp  # noqa: E402

DEFAULT_SETTINGS = {
    "resolution": "Native",
    "fps": 144,
    "bitrate": 25,
    "codec": "H264",
    "show_cursor": True,
    "system_audio": True,
    "microphone": False,
}


def b2s(v):
    return "true" if v else "false"


def s2b(v):
    if isinstance(v, bool):
        return v
    return str(v).strip().lower() in ("1", "true", "yes", "on")


def read_settings(path=SETTINGS_PATH):
    out = {}
    try:
        with open(path, "r", encoding="utf-8-sig") as f:
            for line in f:
                line = line.strip()
                if "=" in line:
                    k, v = line.split("=", 1)
                    out[k.strip()] = v.strip()
    except OSError:
        pass
    return out


def write_settings(cfg, path=SETTINGS_PATH):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    lines = [
        "resolution=%s" % cfg["resolution"],
        "fps=%d" % int(cfg["fps"]),
        "bitrate=%d" % int(cfg["bitrate"]),
        "codec=%s" % str(cfg["codec"]).upper(),
        "show_cursor=%s" % b2s(cfg["show_cursor"]),
        "system_audio=%s" % b2s(cfg["system_audio"]),
        "microphone=%s" % b2s(cfg["microphone"]),
    ]
    with open(path, "w", encoding="utf-8", newline="\n") as f:
        f.write("\n".join(lines) + "\n")


def backup_settings(tag):
    os.makedirs(SCRATCH, exist_ok=True)
    dst = os.path.join(SCRATCH, "settings_backup_%s.ini" % tag)
    if os.path.exists(SETTINGS_PATH):
        shutil.copy2(SETTINGS_PATH, dst)
    return dst


def restore_settings(backup_path):
    if backup_path and os.path.exists(backup_path):
        shutil.copy2(backup_path, SETTINGS_PATH)
        return True
    return False


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def list_output_dir():
    try:
        return {n: os.path.getsize(os.path.join(OUTPUT_DIR, n)) for n in os.listdir(OUTPUT_DIR)}
    except Exception:
        return {}


def find_recorder_processes():
    out = []
    for p in psutil.process_iter(["pid", "name"]):
        try:
            if (p.info.get("name") or "").lower().startswith("screenrecorder"):
                out.append(p)
        except Exception:
            pass
    return out


def stray_processes():
    names = ("screenrecorder", "ffplay", "ffmpeg", "clockwin")
    out = []
    for p in psutil.process_iter(["pid", "name"]):
        try:
            n = (p.info.get("name") or "").lower()
            if any(n.startswith(k) for k in names):
                out.append({"pid": p.pid, "name": p.info.get("name")})
        except Exception:
            pass
    return out


def stop_process_tree(p, timeout=3.0):
    if p is None:
        return
    try:
        if p.poll() is None:
            p.terminate()
            try:
                p.wait(timeout)
            except subprocess.TimeoutExpired:
                p.kill()
                p.wait(2)
    except Exception:
        try:
            p.kill()
        except Exception:
            pass


def kill_recorders(verbose=True):
    killed = []
    for p in find_recorder_processes():
        try:
            pid, name = p.pid, p.name()
            p.terminate()
            try:
                p.wait(3)
            except psutil.TimeoutExpired:
                p.kill()
                p.wait(2)
            killed.append({"pid": pid, "name": name})
        except Exception:
            pass
    if verbose and killed:
        print("killed pre-existing recorder processes:", killed, flush=True)
    return killed


def wait_new_file(before, timeout=20.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        cur = list_output_dir()
        new = [n for n in cur if n not in before]
        if new:
            return new[0]
        time.sleep(0.01)
    return None


def wait_size(path, timeout=20.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            if os.path.getsize(path) > 0:
                return time.time()
        except OSError:
            pass
        time.sleep(0.01)
    return None


def wait_saved(path, min_dur=0.0, timeout=30.0, expect_audio=None):
    """Poll until ffprobe succeeds with stable size and duration >= min_dur."""
    deadline = time.monotonic() + timeout
    prev_size = -1
    stable = 0
    last = "not polled"
    while time.monotonic() < deadline:
        try:
            size = os.path.getsize(path)
        except OSError:
            size = -1
        if size > 0 and size == prev_size:
            stable += 1
        else:
            stable = 0
        prev_size = size
        if stable >= 2:
            info = vp.ffprobe_json(path, timeout=3)
            if info:
                v = [s for s in info.get("streams", []) if s.get("codec_type") == "video"]
                a = [s for s in info.get("streams", []) if s.get("codec_type") == "audio"]
                dur = float(info.get("format", {}).get("duration") or 0)
                nb = int(v[0].get("nb_frames") or 0) if v else 0
                ok = bool(v) and nb > 0 and dur >= min_dur
                if expect_audio is True and not a:
                    ok = False
                if expect_audio is False and a:
                    ok = False
                if ok:
                    try:
                        if os.path.getsize(path) == size:
                            return time.time(), info
                    except OSError:
                        pass
                    last = "size changed during ffprobe"
                else:
                    last = "not ready (v=%s nb=%s dur=%.2f)" % (bool(v), nb, dur)
            else:
                last = "ffprobe failed"
        time.sleep(0.025)
    return None, {"error": "not saved within %.1fs: %s" % (timeout, last)}


def move_recording(src, run_name):
    dst_dir = os.path.join(RECORDINGS_DIR, run_name)
    os.makedirs(dst_dir, exist_ok=True)
    dst = os.path.join(dst_dir, os.path.basename(src))
    if os.path.exists(dst):
        os.remove(dst)
    shutil.move(src, dst)
    return dst


def save_json(path, obj):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        json.dump(obj, f, indent=2)


def load_json(path):
    try:
        with open(path, "r", encoding="utf-8") as f:
            return json.load(f)
    except Exception:
        return None


def start_clock(results_dir, x=30, y=30):
    ready = os.path.join(results_dir, "clock_ready.json")
    if os.path.exists(ready):
        os.remove(ready)
    p = subprocess.Popen(
        [sys.executable, os.path.join(BENCH, "clockwin.py"), "--ready-file", ready, "--x", str(x), "--y", str(y)],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    deadline = time.monotonic() + 8
    while not os.path.exists(ready) and time.monotonic() < deadline:
        if p.poll() is not None:
            break
        time.sleep(0.02)
    if not os.path.exists(ready):
        stop_process_tree(p)
        raise RuntimeError("clock window did not become ready")
    geo = load_json(ready)
    time.sleep(0.25)
    return p, geo


def extract_frame_at(path, t, out_png):
    """Extract the video frame at (approximately) output time t seconds."""
    os.makedirs(os.path.dirname(out_png), exist_ok=True)
    p = subprocess.run(
        ["ffmpeg", "-v", "error", "-nostdin", "-y", "-ss", "%.3f" % t, "-i", path,
         "-an", "-sn", "-frames:v", "1", out_png],
        capture_output=True, text=True, timeout=120,
    )
    if p.returncode != 0 or not os.path.exists(out_png):
        return {"ok": False, "error": (p.stderr or "no frame")[-300:]}
    return {"ok": True, "png": out_png, "t_requested": t}


def video_pts_list(path, timeout=120):
    """Video packet pts_time in seconds (list of floats, in file order)."""
    rc, out, err = vp.run_cmd(
        ["ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries", "packet=pts_time",
         "-of", "csv=p=0", path], timeout=timeout)
    pts = []
    if rc == 0:
        for ln in out.splitlines():
            s = ln.strip().strip(",")
            if not s:
                continue
            try:
                pts.append(float(s))
            except ValueError:
                pass
    return rc, pts, err


def launch_app(exe=None, env_extra=None, results_dir=None, tag="app"):
    exe = exe or EXE_V1
    env = os.environ.copy()
    if env_extra:
        env.update(env_extra)
    stdout = stderr = subprocess.DEVNULL
    handles = []
    if results_dir:
        os.makedirs(results_dir, exist_ok=True)
        stdout = open(os.path.join(results_dir, "%s_stdout.log" % tag), "w", encoding="utf-8")
        stderr = open(os.path.join(results_dir, "%s_stderr.log" % tag), "w", encoding="utf-8")
        handles = [stdout, stderr]
    app = subprocess.Popen([exe], cwd=os.path.dirname(exe), env=env, stdout=stdout, stderr=stderr)
    return app, handles


def close_handles(handles):
    for h in handles or []:
        try:
            h.close()
        except Exception:
            pass
