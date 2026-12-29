"""Orientation/color verification on v1: record a known asymmetric quadrant pattern and check
the decoded frame is upright with correct colors (no vertical/horizontal flip, no R/B swap).

Cases: native 1080p144 (zero-copy surface path), 720p60 and 2160p60 (CPU-scaled path).
"""

import argparse
import json
import os
import subprocess
import sys
import time

from PIL import Image

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import common as C  # noqa: E402
import win_ui  # noqa: E402

CFG = {"resolution": "Native", "fps": 144, "bitrate": 25, "codec": "H264",
       "show_cursor": True, "system_audio": True, "microphone": False}

CASES = [
    ("orientation-native-1080p", dict(CFG, resolution="Native", fps=144), (1920, 1080), 4.0),
    ("orientation-scaled-720p", dict(CFG, resolution="720p", fps=60), (1280, 720), 4.0),
    ("orientation-scaled-2160p", dict(CFG, resolution="2160p", fps=60), (3840, 2160), 4.0),
]

# fractions of frame width/height (points are clear of the central Recorder window and labels)
QUAD_POINTS = [
    ("top_left_red", 0.15625, 0.13889, "red"),
    ("top_right_green", 0.84375, 0.13889, "green"),
    ("bottom_left_blue", 0.15625, 0.86111, "blue"),
    ("bottom_right_yellow", 0.84375, 0.86111, "yellow"),
    ("white_marker_tl", 170 / 1920.0, 170 / 1080.0, "white"),
    ("black_marker_tr", 1750 / 1920.0, 170 / 1080.0, "black"),
]


def patch_rgb(im, fx, fy, half=6):
    w, h = im.size
    cx, cy = int(round(fx * w)), int(round(fy * h))
    box = (max(0, cx - half), max(0, cy - half), min(w, cx + half + 1), min(h, cy + half + 1))
    crop = im.crop(box).convert("RGB")
    px = list(crop.getdata())
    n = len(px)
    r = sum(p[0] for p in px) / n
    g = sum(p[1] for p in px) / n
    b = sum(p[2] for p in px) / n
    return [round(r, 1), round(g, 1), round(b, 1)]


def classify(rgb, kind):
    r, g, b = rgb
    if kind == "red":
        return r >= 170 and g <= 70 and b <= 70
    if kind == "green":
        return g >= 170 and r <= 70 and b <= 70
    if kind == "blue":
        return b >= 170 and r <= 70 and g <= 70
    if kind == "yellow":
        return r >= 170 and g >= 170 and b <= 70
    if kind == "white":
        return r >= 180 and g >= 180 and b >= 180
    if kind == "black":
        return r <= 70 and g <= 70 and b <= 70
    return False


def run_case(name, cfg, expect_size, duration):
    res_dir = os.path.join(C.RESULTS_DIR, name)
    os.makedirs(res_dir, exist_ok=True)
    result = {"case": name, "config": cfg, "expected_size": list(expect_size)}
    backup = C.backup_settings("orientation")
    pattern = None
    app = None
    handles = []
    try:
        C.kill_recorders(verbose=False)
        C.write_settings(cfg)
        ready = os.path.join(res_dir, "pattern_ready.json")
        if os.path.exists(ready):
            os.remove(ready)
        pattern = subprocess.Popen(
            [sys.executable, os.path.join(HERE, "pattern_window.py"), "--ready-file", ready],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = time.monotonic() + 8
        while not os.path.exists(ready) and time.monotonic() < deadline:
            time.sleep(0.02)
        if not os.path.exists(ready):
            raise RuntimeError("pattern window did not become ready")
        time.sleep(0.5)

        stats_path = os.path.join(res_dir, "stats.json")
        if os.path.exists(stats_path):
            os.remove(stats_path)
        app, handles = C.launch_app(env_extra={"RECORDER_STATS_PATH": stats_path}, results_dir=res_dir, tag="app")
        hwnd = win_ui.find_window("Recorder", 20, pid=app.pid)
        if not hwnd:
            raise RuntimeError("Recorder window not found")
        time.sleep(0.6)
        before = C.list_output_dir()
        t_f9 = C.hotkey.press_f9()[0]
        fname = C.wait_new_file(before, timeout=20)
        if not fname:
            raise RuntimeError("no output file appeared")
        t_appear = time.time()
        rec = os.path.join(C.OUTPUT_DIR, fname)
        t_cap = C.wait_size(rec, timeout=20)
        if not t_cap:
            raise RuntimeError("output file stayed empty")
        time.sleep(duration)
        t_stop = C.hotkey.press_f9()[0]
        t_saved, info = C.wait_saved(rec, min_dur=duration - 1.0, timeout=90)
        result.update({"f9_to_file_appear_s": round(t_appear - t_f9, 3),
                       "f9_to_capture_start_s": round(t_cap - t_f9, 3),
                       "output_name": fname, "stop_to_saved_s": round(t_saved - t_stop, 3) if t_saved else None,
                       "saved": bool(t_saved)})
        time.sleep(0.3)
        C.stop_process_tree(app)
        app = None
        C.close_handles(handles)
        C.stop_process_tree(pattern)
        pattern = None
        dst = C.move_recording(rec, name)
        result["recording_path"] = dst
        summary = C.vp.stream_summary(C.vp.ffprobe_json(dst, timeout=10))
        result["streams"] = summary
        dc = C.vp.decode_check(dst)
        result["decode_check"] = {"ok": dc["ok"], "error_count": dc["error_count"], "error_lines": dc["error_lines"][:5]}
        if os.path.exists(stats_path):
            result["stats"] = C.load_json(stats_path)

        # extract a frame mid-recording and check orientation/colors
        png = os.path.join(res_dir, "frame.png")
        ef = C.extract_frame_at(dst, 2.0, png)
        result["frame_extract"] = ef
        checks = []
        if ef.get("ok"):
            with Image.open(png) as im:
                im.load()
                w, h = im.size
                result["frame_size"] = [w, h]
                result["size_ok"] = (w, h) == tuple(expect_size)
                for label, fx, fy, kind in QUAD_POINTS:
                    rgb = patch_rgb(im, fx, fy)
                    ok = classify(rgb, kind)
                    checks.append({"point": label, "expected": kind, "fraction": [fx, fy], "rgb": rgb, "ok": ok})
        result["color_checks"] = checks
        v = (summary or {}).get("video") or {}
        result["assertions"] = {
            "saved": bool(t_saved),
            "codec_h264": v.get("codec_name") == "h264",
            "size_ok": bool(result.get("size_ok")),
            "decode_clean": dc["ok"] and dc["error_count"] == 0,
            "all_colors_ok": bool(checks) and all(c["ok"] for c in checks),
        }
        result["ok"] = all(result["assertions"].values())
    except Exception as e:
        import traceback
        result["error"] = "%s: %s" % (type(e).__name__, e)
        result["traceback"] = traceback.format_exc()
        result["ok"] = False
    finally:
        C.stop_process_tree(app)
        C.stop_process_tree(pattern)
        C.close_handles(handles)
        C.kill_recorders(verbose=False)
        C.restore_settings(backup)
        if "output_name" in result and "recording_path" not in result:
            src = os.path.join(C.OUTPUT_DIR, result["output_name"])
            if os.path.exists(src):
                try:
                    result["recording_path"] = C.move_recording(src, name)
                except Exception:
                    pass
    C.save_json(os.path.join(res_dir, "result.json"), result)
    print(json.dumps({k: result.get(k) for k in ("case", "ok", "frame_size", "assertions", "color_checks", "error")}, indent=1), flush=True)
    return result


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--only", default="")
    args = ap.parse_args()
    if not os.path.exists(C.ORIG_SETTINGS_BACKUP):
        C.backup_settings("orig")
    out = []
    for name, cfg, size, dur in CASES:
        if args.only and not name.startswith(args.only):
            continue
        out.append(run_case(name, cfg, size, dur))
    C.save_json(os.path.join(C.RESULTS_DIR, "orientation_summary.json"),
                {"runs": [{k: r.get(k) for k in ("case", "ok", "assertions", "frame_size", "error")} for r in out]})
    sys.exit(0 if all(r.get("ok") for r in out) else 1)


if __name__ == "__main__":
    main()
