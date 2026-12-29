"""ffprobe / ffmpeg helpers for the recorder bench."""

import json
import os
import re
import subprocess
import tempfile

EXPECTED_CODEC = {"H264": "h264", "HEVC": "hevc"}
RESOLUTION_SIZES = {
    "1080p": (1920, 1080),
    "720p": (1280, 720),
    "480p": (854, 480),
    "1440p": (2560, 1440),
    "2160p": (3840, 2160),
}


def expected_size(resolution, monitor_w=1920, monitor_h=1080):
    r = resolution.lower()
    if r == "native":
        return monitor_w, monitor_h
    return RESOLUTION_SIZES[r]


def run_cmd(args, timeout=30):
    try:
        p = subprocess.run(args, capture_output=True, text=True, timeout=timeout,
                           encoding="utf-8", errors="replace")
        return p.returncode, p.stdout, p.stderr
    except subprocess.TimeoutExpired:
        return -9, "", "timeout"


def ffprobe_json(path, timeout=5):
    rc, out, err = run_cmd(["ffprobe", "-v", "error", "-print_format", "json",
                            "-show_format", "-show_streams", path], timeout=timeout)
    if rc != 0 or not out.strip():
        return None
    try:
        return json.loads(out)
    except Exception:
        return None


def stream_summary(info):
    if not info:
        return None
    out = {"format": {}, "video": None, "audio": None}
    fmt = info.get("format", {})
    out["format"] = {
        "format_name": fmt.get("format_name"),
        "duration": _f(fmt.get("duration")),
        "size": _i(fmt.get("size")),
        "bit_rate": _i(fmt.get("bit_rate")),
    }
    for s in info.get("streams", []):
        if s.get("codec_type") == "video" and out["video"] is None:
            out["video"] = {
                "codec_name": s.get("codec_name"),
                "profile": s.get("profile"),
                "width": _i(s.get("width")),
                "height": _i(s.get("height")),
                "avg_frame_rate": s.get("avg_frame_rate"),
                "r_frame_rate": s.get("r_frame_rate"),
                "nb_frames": _i(s.get("nb_frames")),
                "duration": _f(s.get("duration")),
                "pix_fmt": s.get("pix_fmt"),
                "bit_rate": _i(s.get("bit_rate")),
            }
        elif s.get("codec_type") == "audio" and out["audio"] is None:
            out["audio"] = {
                "codec_name": s.get("codec_name"),
                "sample_rate": _i(s.get("sample_rate")),
                "channels": _i(s.get("channels")),
                "duration": _f(s.get("duration")),
                "bit_rate": _i(s.get("bit_rate")),
            }
    return out


def _f(v):
    try:
        return float(v)
    except Exception:
        return None


def _i(v):
    try:
        return int(v)
    except Exception:
        return None


def saved_criterion(info, cfg, min_duration):
    """Return (ok, reason). Checks expected streams and minimum duration on an ffprobe result."""
    if not info:
        return False, "ffprobe failed"
    v = [s for s in info.get("streams", []) if s.get("codec_type") == "video"]
    a = [s for s in info.get("streams", []) if s.get("codec_type") == "audio"]
    if not v:
        return False, "no video stream"
    codec = v[0].get("codec_name", "")
    want_codec = EXPECTED_CODEC.get(cfg["codec"].upper(), cfg["codec"].lower())
    if codec != want_codec:
        return False, "codec %s != %s" % (codec, want_codec)
    w, h = v[0].get("width"), v[0].get("height")
    ew, eh = expected_size(cfg["resolution"], cfg.get("monitor_w", 1920), cfg.get("monitor_h", 1080))
    if (w, h) != (ew, eh):
        return False, "size %sx%s != %dx%d" % (w, h, ew, eh)
    want_audio = bool(cfg.get("system_audio")) or bool(cfg.get("microphone"))
    if want_audio and not a:
        return False, "no audio stream yet"
    fmt = info.get("format", {})
    dur = _f(fmt.get("duration"))
    if dur is None:
        return False, "no duration"
    if dur < min_duration:
        return False, "duration %.2f < %.2f" % (dur, min_duration)
    nb = _i(v[0].get("nb_frames"))
    if not nb or nb <= 0:
        return False, "no nb_frames"
    return True, "ok"


def decode_check(path, timeout=300):
    """Run `ffmpeg -v error -i path -f null -`; returns list of non-empty error lines."""
    rc, out, err = run_cmd(["ffmpeg", "-v", "error", "-nostdin", "-i", path, "-f", "null", "-"], timeout=timeout)
    lines = [ln for ln in (out + "\n" + err).splitlines() if ln.strip()]
    return {"rc": rc, "error_lines": lines, "error_count": len(lines), "ok": rc == 0 and len(lines) == 0}


def frame_pts_list(path, timeout=120):
    """All video frame pts_time values (float seconds) via ffprobe."""
    rc, out, err = run_cmd(["ffprobe", "-v", "error", "-select_streams", "v:0",
                            "-show_entries", "frame=pts_time,best_effort_timestamp_time",
                            "-of", "csv=p=0", path], timeout=timeout)
    pts = []
    if rc == 0:
        for ln in out.splitlines():
            parts = [p for p in ln.strip().split(",") if p]
            for p in parts:
                try:
                    pts.append(float(p))
                    break
                except Exception:
                    continue
    return rc, pts, err


def packet_pts_list(path, timeout=120):
    """Video packet pts_time with flags, last ones; used to find the last video packet."""
    rc, out, err = run_cmd(["ffprobe", "-v", "error", "-select_streams", "v:0",
                            "-show_entries", "packet=pts_time,flags",
                            "-of", "csv=p=0", path], timeout=timeout)
    pkts = []
    if rc == 0:
        for ln in out.splitlines():
            parts = ln.strip().split(",")
            if len(parts) >= 2:
                try:
                    pkts.append((float(parts[0]), parts[1]))
                except Exception:
                    pass
    return rc, pkts, err


def extract_last_frame(path, out_png, seek_back=0.75, timeout=180):
    """Extract the LAST video frame of the file to out_png. Returns details dict."""
    rc, pts, err = frame_pts_list(path, timeout=timeout)
    rc2, pkts, err2 = packet_pts_list(path, timeout=timeout)
    details = {"frame_pts_rc": rc, "frame_count": len(pts), "last_frame_pts": pts[-1] if pts else None,
               "first_frame_pts": pts[0] if pts else None,
               "packet_rc": rc2, "packet_count": len(pkts),
               "last_packet_pts": pkts[-1][0] if pkts else None,
               "last_key_packet_pts": next((p for p, f in reversed(pkts) if "K" in f), None)}
    last = pts[-1] if pts else (pkts[-1][0] if pkts else None)
    if last is None:
        details["ok"] = False
        details["error"] = "no frames found: " + (err or err2)[-300:]
        return details
    seek = max(0.0, last - seek_back)
    tmpdir = tempfile.mkdtemp(prefix="lastframe_")
    pat = os.path.join(tmpdir, "f_%06d.png")
    rc3, out3, err3 = run_cmd(["ffmpeg", "-v", "error", "-nostdin", "-y", "-ss", "%.3f" % seek,
                               "-i", path, "-an", "-sn", "-fps_mode", "passthrough", pat], timeout=timeout)
    frames = sorted(f for f in os.listdir(tmpdir) if f.startswith("f_") and f.endswith(".png"))
    details["seek_s"] = seek
    details["decoded_frames_from_seek"] = len(frames)
    details["extract_rc"] = rc3
    if rc3 != 0 or not frames:
        details["ok"] = False
        details["error"] = (err3 or "no frames extracted")[-500:]
        return details
    src = os.path.join(tmpdir, frames[-1])
    os.replace(src, out_png)
    details["ok"] = True
    details["last_frame_image"] = out_png
    return details
