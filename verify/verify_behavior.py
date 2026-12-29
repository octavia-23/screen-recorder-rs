"""Behavioral checks on frozen v1: countdown, F10 pause/resume, close-button during recording,
settings persistence across restart, RECENT list + display selection screenshots."""

import argparse
import json
import os
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import common as C  # noqa: E402
import win_ui  # noqa: E402

CFG = dict(C.DEFAULT_SETTINGS)

# client-area click coordinates (physical px at 125% DPI, client origin from ClientToScreen)
COORD = {
    "res_Native": (181, 379), "res_2160p": (266, 379), "res_1440p": (335, 379),
    "res_1080p": (402, 379), "res_720p": (471, 379), "res_480p": (539, 379),
    "fps_30": (181, 464), "fps_60": (227, 464), "fps_120": (271, 464), "fps_144": (319, 464),
    "br_10": (418, 464), "br_25": (466, 464), "br_50": (512, 464), "br_100": (561, 464),
    "codec_H264": (185, 550), "codec_HEVC": (262, 550),
    "cursor_toggle": (683, 467), "audio_toggle": (436, 553), "mic_toggle": (683, 553),
    "close_button": (871, 28),
}
OFFSETS = [(0, 0), (0, -8), (0, 8), (-8, 0), (8, 0), (0, -14), (0, 14), (-14, 0), (14, 0)]


def click_close_button(hwnd):
    l, t, r, b = win_ui.client_rect_screen(hwnd)
    cx, cy = COORD["close_button"]
    win_ui.user32.SetCursorPos(int(l + cx), int(t + cy))
    time.sleep(0.08)
    t_down = time.time()
    win_ui.user32.mouse_event(win_ui.MOUSEEVENTF_LEFTDOWN, 0, 0, 0, 0)
    time.sleep(0.04)
    win_ui.user32.mouse_event(win_ui.MOUSEEVENTF_LEFTUP, 0, 0, 0, 0)
    return t_down


def wait_exit(app, timeout=15.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if app.poll() is not None:
            return time.time()
        time.sleep(0.01)
    return None


def click_tab(hwnd, key, expect, coord_name):
    x, y = COORD[coord_name]
    log = []
    for dx, dy in OFFSETS:
        win_ui.click_client(hwnd, x + dx, y + dy)
        time.sleep(0.18)
        s = C.read_settings()
        log.append({"offset": [dx, dy], "value": s.get(key)})
        if s.get(key) == expect:
            return {"key": key, "expect": expect, "ok": True, "clicked_client": [x + dx, y + dy], "tries": log}
    return {"key": key, "expect": expect, "ok": False, "clicked_client": [x, y], "tries": log}


def click_toggle(hwnd, key, expect, coord_name):
    x, y = COORD[coord_name]
    log = []
    before = C.read_settings().get(key)
    for dx, dy in OFFSETS:
        win_ui.click_client(hwnd, x + dx, y + dy)
        time.sleep(0.18)
        after = C.read_settings().get(key)
        log.append({"offset": [dx, dy], "before": before, "after": after})
        if after != before:
            return {"key": key, "expect": expect, "ok": after == expect, "clicked_client": [x + dx, y + dy], "tries": log}
    return {"key": key, "expect": expect, "ok": False, "clicked_client": [x, y], "tries": log}


def case_countdown():
    name = "behavior-countdown"
    res_dir = os.path.join(C.RESULTS_DIR, name)
    os.makedirs(res_dir, exist_ok=True)
    result = {"case": name}
    backup = C.backup_settings("behavior")
    app = None
    handles = []
    try:
        C.kill_recorders(verbose=False)
        C.write_settings(CFG)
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
        fname = None
        t_appear = None
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            new = [n for n in C.list_output_dir() if n not in before]
            if new:
                fname = new[0]
                t_appear = time.time()
                break
            time.sleep(0.005)
        if not fname:
            raise RuntimeError("no output file appeared")
        rec = os.path.join(C.OUTPUT_DIR, fname)
        t_cap = C.wait_size(rec, timeout=20)
        time.sleep(1.5)
        t_stop = C.hotkey.press_f9()[0]
        t_saved, info = C.wait_saved(rec, min_dur=0.5, timeout=20)
        time.sleep(0.25)
        C.stop_process_tree(app)
        app = None
        C.close_handles(handles)
        dst = C.move_recording(rec, name)
        summary = C.vp.stream_summary(C.vp.ffprobe_json(dst, timeout=10))
        dc = C.vp.decode_check(dst)
        stats = C.load_json(stats_path)
        appear_s = round(t_appear - t_f9, 3)
        capture_s = round(t_cap - t_f9, 3) if t_cap else None
        result.update({
            "output_name": fname, "recording_path": dst,
            "f9_to_file_appear_s": appear_s,
            "f9_to_capture_start_s": capture_s,
            "countdown_expected_s": 3.0,
            "stop_to_saved_s": round(t_saved - t_stop, 3) if t_saved else None,
            "streams": summary,
            "decode_check": {"ok": dc["ok"], "error_count": dc["error_count"], "error_lines": dc["error_lines"][:5]},
            "stats": stats,
        })
        if stats and stats.get("last_frame_ts") and stats.get("first_frame_ts"):
            result["stats_span_s"] = round((stats["last_frame_ts"] - stats["first_frame_ts"]) / 1e7, 3)
        result["assertions"] = {
            "saved": bool(t_saved),
            "countdown_file_appear_2.8_to_3.8s": 2.8 <= appear_s <= 3.8,
            "capture_started_after_countdown": capture_s is not None and capture_s >= 2.9,
            "decode_clean": dc["ok"] and dc["error_count"] == 0,
            "video_present": bool(summary and summary.get("video")),
        }
        result["ok"] = all(result["assertions"].values())
    except Exception as e:
        import traceback
        result["error"] = "%s: %s" % (type(e).__name__, e)
        result["traceback"] = traceback.format_exc()
        result["ok"] = False
    finally:
        C.stop_process_tree(app)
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
    print(json.dumps({k: result.get(k) for k in ("case", "ok", "assertions", "f9_to_file_appear_s",
                                                 "f9_to_capture_start_s", "error")}, indent=1), flush=True)
    return result


def case_pause():
    name = "behavior-pause"
    res_dir = os.path.join(C.RESULTS_DIR, name)
    os.makedirs(res_dir, exist_ok=True)
    result = {"case": name}
    backup = C.backup_settings("behavior")
    app = None
    handles = []
    clock = None
    try:
        C.kill_recorders(verbose=False)
        C.write_settings(CFG)
        clock, geo = C.start_clock(res_dir, 30, 30)
        result["clock_geometry"] = geo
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
        time.sleep(2.5)
        t_p1 = win_ui.press_f10()
        time.sleep(3.0)
        t_r1 = win_ui.press_f10()
        time.sleep(2.5)
        t_stop = C.hotkey.press_f9()[0]
        t_saved, info = C.wait_saved(rec, min_dur=3.0, timeout=25)
        time.sleep(0.25)
        C.stop_process_tree(app)
        app = None
        C.close_handles(handles)
        C.stop_process_tree(clock)
        clock = None
        dst = C.move_recording(rec, name)
        summary = C.vp.stream_summary(C.vp.ffprobe_json(dst, timeout=10))
        dc = C.vp.decode_check(dst)
        stats = C.load_json(stats_path)
        rc, pts, perr = C.video_pts_list(dst)
        deltas = [round(pts[i + 1] - pts[i], 6) for i in range(len(pts) - 1)]
        decreasing = sum(1 for d in deltas if d < -1e-6)
        max_delta = max(deltas) if deltas else None
        med_delta = sorted(deltas)[len(deltas) // 2] if deltas else None
        big_gaps = [{"i": i, "delta": d, "pts": pts[i]} for i, d in enumerate(deltas) if d > 0.15]
        pause_wall = t_r1 - t_p1
        total_wall = t_stop - t_cap
        active_wall = total_wall - pause_wall
        v = (summary or {}).get("video") or {}
        a = (summary or {}).get("audio") or {}
        v_dur = v.get("duration") or (summary or {}).get("format", {}).get("duration")
        a_dur = a.get("duration") if a else None

        # clock proof: screen clock keeps running during the pause while output PTS is compressed
        out_dur = (summary or {}).get("format", {}).get("duration") or 0
        sample_times = [t for t in [0.7, 1.6, 2.2, 2.7, 3.1, 3.5, 4.2, 4.9, 5.6] if t < out_dur - 0.08]
        clock_samples = []
        for t in sample_times:
            png = os.path.join(res_dir, "frame_t%.2f.png" % t)
            ef = C.extract_frame_at(dst, t, png)
            if not ef.get("ok"):
                clock_samples.append({"t": t, "ok": False, "error": ef.get("error")})
                continue
            dec = C.clock_decode.decode_file(png, geo, int(time.time() * 1000))
            clock_samples.append({"t": t, "ok": dec["ok"], "clock_ms": dec["clock_ms"],
                                  "orientation": dec["orientation"], "crc_ok": dec["crc_ok"], "png": png})
        valid = [s for s in clock_samples if s.get("ok")]
        jumps = []
        for i in range(1, len(valid)):
            s0, s1 = valid[i - 1], valid[i]
            dt_out = s1["t"] - s0["t"]
            dt_clock = (s1["clock_ms"] - s0["clock_ms"]) / 1000.0
            jumps.append({"t0": s0["t"], "t1": s1["t"], "dt_out": round(dt_out, 3),
                          "dt_clock": round(dt_clock, 3), "pause_shift": round(dt_clock - dt_out, 3)})
        max_jump = max(jumps, key=lambda j: j["pause_shift"]) if jumps else None
        result.update({
            "output_name": fname, "recording_path": dst,
            "timing": {
                "f9_to_file_appear_s": round(t_appear - t_f9, 3),
                "total_wall_s": round(total_wall, 3),
                "pause_wall_s": round(pause_wall, 3),
                "active_wall_s": round(active_wall, 3),
                "output_duration_s": out_dur,
                "output_minus_active_wall_s": round(out_dur - active_wall, 3),
                "stop_to_saved_s": round(t_saved - t_stop, 3) if t_saved else None,
            },
            "streams": summary,
            "decode_check": {"ok": dc["ok"], "error_count": dc["error_count"], "error_lines": dc["error_lines"][:5]},
            "stats": stats,
            "pts": {
                "packet_count": len(pts), "rc": rc, "error": perr[-200:] if perr else "",
                "first_pts": pts[0] if pts else None, "last_pts": pts[-1] if pts else None,
                "decreasing_count": decreasing, "max_delta_s": max_delta, "median_delta_s": med_delta,
                "gaps_over_150ms": big_gaps[:10], "gap_count_over_150ms": len(big_gaps),
            },
            "clock_samples": clock_samples,
            "clock_jumps": jumps,
            "clock_max_pause_shift": max_jump,
        })
        result["assertions"] = {
            "saved": bool(t_saved),
            "decode_clean": dc["ok"] and dc["error_count"] == 0,
            "duration_matches_active_wall_within_0.35s": abs(out_dur - active_wall) <= 0.35,
            "pts_monotonic": decreasing == 0 and len(pts) > 0,
            "no_timeline_gap_over_150ms": len(big_gaps) == 0,
            "audio_matches_video_within_0.25s": (a_dur is not None and v_dur is not None and abs(a_dur - v_dur) <= 0.25),
            "clock_decoded_all": len(valid) == len(sample_times) and len(valid) >= 4,
            "clock_orientation_normal": all(s.get("orientation") == "normal" for s in valid),
            "pause_compressed_clock_jump_matches_pause": bool(max_jump) and abs(max_jump["pause_shift"] - pause_wall) <= 0.45,
        }
        result["ok"] = all(result["assertions"].values())
    except Exception as e:
        import traceback
        result["error"] = "%s: %s" % (type(e).__name__, e)
        result["traceback"] = traceback.format_exc()
        result["ok"] = False
    finally:
        C.stop_process_tree(app)
        C.stop_process_tree(clock)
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
    print(json.dumps({k: result.get(k) for k in ("case", "ok", "assertions", "timing", "clock_max_pause_shift",
                                                 "pts", "error")}, indent=1), flush=True)
    return result


def case_close():
    name = "behavior-close"
    res_dir = os.path.join(C.RESULTS_DIR, name)
    os.makedirs(res_dir, exist_ok=True)
    result = {"case": name}
    backup = C.backup_settings("behavior")
    app = None
    handles = []
    try:
        C.kill_recorders(verbose=False)
        C.write_settings(CFG)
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
        rec = os.path.join(C.OUTPUT_DIR, fname)
        t_cap = C.wait_size(rec, timeout=20)
        if not t_cap:
            raise RuntimeError("output file stayed empty")
        time.sleep(3.0)
        win_ui.foreground(hwnd)
        time.sleep(0.15)
        shot = os.path.join(res_dir, "before_close.png")
        win_ui.screenshot(hwnd, shot)
        t_close = click_close_button(hwnd)
        t_exit = wait_exit(app, timeout=15.0)
        app_exit_s = round(t_exit - t_close, 3) if t_exit else None
        t_saved, info = C.wait_saved(rec, min_dur=1.5, timeout=15)
        close_to_saved_s = round(t_saved - t_close, 3) if t_saved else None
        time.sleep(0.2)
        if app.poll() is None:
            C.stop_process_tree(app)
        app = None
        C.close_handles(handles)
        dst = C.move_recording(rec, name)
        summary = C.vp.stream_summary(C.vp.ffprobe_json(dst, timeout=10))
        dc = C.vp.decode_check(dst)
        stats = C.load_json(stats_path)
        v = (summary or {}).get("video") or {}
        a = (summary or {}).get("audio") or {}
        out_dur = (summary or {}).get("format", {}).get("duration") or 0
        result.update({
            "output_name": fname, "recording_path": dst, "screenshot": shot,
            "t_close_wall": t_close, "app_exit_s": app_exit_s, "close_to_saved_s": close_to_saved_s,
            "streams": summary,
            "decode_check": {"ok": dc["ok"], "error_count": dc["error_count"], "error_lines": dc["error_lines"][:5]},
            "stats": stats,
        })
        result["assertions"] = {
            "app_exited_by_itself": t_exit is not None,
            "app_exit_prompt_under_2s": app_exit_s is not None and app_exit_s <= 2.0,
            "saved_valid": bool(t_saved),
            "decode_clean": dc["ok"] and dc["error_count"] == 0,
            "duration_about_3s": 2.4 <= out_dur <= 4.5,
            "video_frames_present": bool(v.get("nb_frames")),
            "audio_present": bool(a),
            "audio_matches_video_within_0.3s": bool(a and v.get("duration") and abs(a["duration"] - v["duration"]) <= 0.3),
        }
        result["ok"] = all(result["assertions"].values())
    except Exception as e:
        import traceback
        result["error"] = "%s: %s" % (type(e).__name__, e)
        result["traceback"] = traceback.format_exc()
        result["ok"] = False
    finally:
        if app is not None and app.poll() is None:
            C.stop_process_tree(app)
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
    print(json.dumps({k: result.get(k) for k in ("case", "ok", "assertions", "app_exit_s", "close_to_saved_s", "error")}, indent=1), flush=True)
    return result


def case_settings():
    name = "behavior-settings"
    res_dir = os.path.join(C.RESULTS_DIR, name)
    os.makedirs(res_dir, exist_ok=True)
    result = {"case": name}
    backup = C.backup_settings("behavior")
    orig_text = open(backup, "r", encoding="utf-8").read() if os.path.exists(backup) else None
    app = None
    handles = []
    try:
        C.kill_recorders(verbose=False)
        C.write_settings(CFG)
        app, handles = C.launch_app(results_dir=res_dir, tag="app1")
        hwnd = win_ui.find_window("Recorder", 20, pid=app.pid)
        if not hwnd:
            raise RuntimeError("Recorder window not found (launch 1)")
        time.sleep(0.7)
        win_ui.foreground(hwnd)
        time.sleep(0.2)
        shot_default = os.path.join(res_dir, "ui_default.png")
        im = win_ui.screenshot(hwnd, shot_default)
        im.crop((0, 250, im.size[0], 312)).resize((im.size[0] * 2, 124)).save(os.path.join(res_dir, "display_row.png"))

        clicks = [
            click_tab(hwnd, "resolution", "720p", "res_720p"),
            click_tab(hwnd, "fps", "60", "fps_60"),
            click_tab(hwnd, "bitrate", "50", "br_50"),
            click_tab(hwnd, "codec", "HEVC", "codec_HEVC"),
            click_toggle(hwnd, "show_cursor", "false", "cursor_toggle"),
        ]
        result["clicks"] = clicks
        result["settings_after_changes"] = C.read_settings()
        win_ui.screenshot(hwnd, os.path.join(res_dir, "ui_changed.png"))

        t_close = click_close_button(hwnd)
        t_exit = wait_exit(app, timeout=5.0)
        if t_exit is None:
            C.stop_process_tree(app)
        app = None
        C.close_handles(handles)
        result["settings_after_close"] = C.read_settings()
        result["close_exit_s"] = round(t_exit - t_close, 3) if t_exit else None

        # restart: app must load the persisted settings and apply them when recording
        time.sleep(0.6)
        stats_path = os.path.join(res_dir, "stats.json")
        app, handles = C.launch_app(env_extra={"RECORDER_STATS_PATH": stats_path}, results_dir=res_dir, tag="app2")
        hwnd = win_ui.find_window("Recorder", 20, pid=app.pid)
        if not hwnd:
            raise RuntimeError("Recorder window not found (launch 2)")
        time.sleep(0.7)
        win_ui.foreground(hwnd)
        time.sleep(0.2)
        win_ui.screenshot(hwnd, os.path.join(res_dir, "ui_restarted.png"))
        result["settings_after_relaunch"] = C.read_settings()

        before = C.list_output_dir()
        t_f9 = C.hotkey.press_f9()[0]
        fname = C.wait_new_file(before, timeout=20)
        if not fname:
            raise RuntimeError("no output file appeared (relaunch recording)")
        rec = os.path.join(C.OUTPUT_DIR, fname)
        t_cap = C.wait_size(rec, timeout=20)
        time.sleep(1.6)
        win_ui.foreground(hwnd)
        time.sleep(0.1)
        win_ui.screenshot(hwnd, os.path.join(res_dir, "ui_recording_persisted.png"))
        time.sleep(1.6)
        t_stop = C.hotkey.press_f9()[0]
        t_saved, info = C.wait_saved(rec, min_dur=2.0, timeout=20)
        time.sleep(0.25)
        C.stop_process_tree(app)
        app = None
        C.close_handles(handles)
        dst = C.move_recording(rec, name)
        summary = C.vp.stream_summary(C.vp.ffprobe_json(dst, timeout=10))
        dc = C.vp.decode_check(dst)
        stats = C.load_json(stats_path)
        v = (summary or {}).get("video") or {}
        a = (summary or {}).get("audio") or {}
        result.update({
            "output_name": fname, "recording_path": dst, "streams": summary,
            "decode_check": {"ok": dc["ok"], "error_count": dc["error_count"], "error_lines": dc["error_lines"][:5]},
            "stats": stats,
        })
        want = {"resolution": "720p", "fps": "60", "bitrate": "50", "codec": "HEVC",
                "show_cursor": "false", "system_audio": "true", "microphone": "false"}
        result["assertions"] = {
            "ui_clicks_all_applied": all(c["ok"] for c in clicks),
            "settings_file_matches_changed": result["settings_after_changes"] == want,
            "settings_survive_close": result["settings_after_close"] == want,
            "settings_survive_relaunch": result["settings_after_relaunch"] == want,
            "relaunch_record_saved": bool(t_saved),
            "relaunch_video_1280x720": (v.get("width"), v.get("height")) == (1280, 720),
            "relaunch_codec_hevc": v.get("codec_name") == "hevc",
            "relaunch_fps_60": v.get("avg_frame_rate") in ("60/1", "60/1.0", "60"),
            "relaunch_audio_present": bool(a),
            "decode_clean": dc["ok"] and dc["error_count"] == 0,
        }
        result["ok"] = all(result["assertions"].values())
    except Exception as e:
        import traceback
        result["error"] = "%s: %s" % (type(e).__name__, e)
        result["traceback"] = traceback.format_exc()
        result["ok"] = False
    finally:
        C.stop_process_tree(app)
        C.close_handles(handles)
        C.kill_recorders(verbose=False)
        C.restore_settings(backup)
        restored_text = open(C.SETTINGS_PATH, "r", encoding="utf-8").read() if os.path.exists(C.SETTINGS_PATH) else None
        result["settings_restored_ok"] = (restored_text == orig_text)
        result["settings_after_restore"] = C.read_settings()
        if "output_name" in result and "recording_path" not in result:
            src = os.path.join(C.OUTPUT_DIR, result["output_name"])
            if os.path.exists(src):
                try:
                    result["recording_path"] = C.move_recording(src, name)
                except Exception:
                    pass
    C.save_json(os.path.join(res_dir, "result.json"), result)
    print(json.dumps({k: result.get(k) for k in ("case", "ok", "assertions", "settings_after_changes",
                                                 "settings_after_relaunch", "settings_restored_ok", "error")}, indent=1), flush=True)
    return result


def case_recent():
    name = "behavior-recent-display"
    res_dir = os.path.join(C.RESULTS_DIR, name)
    os.makedirs(res_dir, exist_ok=True)
    result = {"case": name}
    backup = C.backup_settings("behavior")
    app = None
    handles = []
    try:
        C.kill_recorders(verbose=False)
        C.write_settings(CFG)
        app, handles = C.launch_app(results_dir=res_dir, tag="app")
        hwnd = win_ui.find_window("Recorder", 20, pid=app.pid)
        if not hwnd:
            raise RuntimeError("Recorder window not found")
        time.sleep(0.7)
        win_ui.foreground(hwnd)
        time.sleep(0.2)
        im = win_ui.screenshot(hwnd, os.path.join(res_dir, "ui_default_display.png"))
        im.crop((0, 250, im.size[0], 312)).resize((im.size[0] * 2, 124)).save(os.path.join(res_dir, "display_row.png"))

        before = C.list_output_dir()
        t_f9 = C.hotkey.press_f9()[0]
        fname = C.wait_new_file(before, timeout=20)
        if not fname:
            raise RuntimeError("no output file appeared")
        rec = os.path.join(C.OUTPUT_DIR, fname)
        t_cap = C.wait_size(rec, timeout=20)
        time.sleep(3.0)
        t_stop = C.hotkey.press_f9()[0]
        t_saved, info = C.wait_saved(rec, min_dur=2.0, timeout=20)
        time.sleep(1.0)
        win_ui.foreground(hwnd)
        time.sleep(0.2)
        im2 = win_ui.screenshot(hwnd, os.path.join(res_dir, "recent_after_record.png"))
        im2.crop((0, 560, im2.size[0], 700)).resize((im2.size[0] * 2, 280)).save(os.path.join(res_dir, "recent_band.png"))
        file_present_at_screenshot = os.path.exists(rec)
        time.sleep(0.2)
        C.stop_process_tree(app)
        app = None
        C.close_handles(handles)
        dst = C.move_recording(rec, name)
        summary = C.vp.stream_summary(C.vp.ffprobe_json(dst, timeout=10))
        dc = C.vp.decode_check(dst)
        result.update({
            "output_name": fname, "recording_path": dst,
            "file_present_in_output_dir_at_screenshot": file_present_at_screenshot,
            "stop_to_saved_s": round(t_saved - t_stop, 3) if t_saved else None,
            "streams": summary,
            "decode_check": {"ok": dc["ok"], "error_count": dc["error_count"], "error_lines": dc["error_lines"][:5]},
            "screenshots": {
                "default": os.path.join(res_dir, "ui_default_display.png"),
                "display_row": os.path.join(res_dir, "display_row.png"),
                "recent_after_record": os.path.join(res_dir, "recent_after_record.png"),
                "recent_band": os.path.join(res_dir, "recent_band.png"),
            },
        })
        v = (summary or {}).get("video") or {}
        result["assertions"] = {
            "saved": bool(t_saved),
            "file_present_at_screenshot": file_present_at_screenshot,
            "decode_clean": dc["ok"] and dc["error_count"] == 0,
            "video_1920x1080_h264_144": (v.get("width"), v.get("height"), v.get("codec_name"), v.get("avg_frame_rate")) == (1920, 1080, "h264", "144/1"),
            "screenshots_captured": all(os.path.exists(p) for p in result["screenshots"].values()),
        }
        result["ok"] = all(result["assertions"].values())
    except Exception as e:
        import traceback
        result["error"] = "%s: %s" % (type(e).__name__, e)
        result["traceback"] = traceback.format_exc()
        result["ok"] = False
    finally:
        C.stop_process_tree(app)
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
    print(json.dumps({k: result.get(k) for k in ("case", "ok", "assertions", "output_name", "error")}, indent=1), flush=True)
    return result


CASES = {"countdown": case_countdown, "pause": case_pause, "close": case_close,
         "settings": case_settings, "recent": case_recent}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--case", default="all")
    args = ap.parse_args()
    if not os.path.exists(C.ORIG_SETTINGS_BACKUP):
        C.backup_settings("orig")
    names = list(CASES) if args.case == "all" else [c.strip() for c in args.case.split(",") if c.strip()]
    results = {}
    for n in names:
        results[n] = CASES[n]()
    C.save_json(os.path.join(C.RESULTS_DIR, "behavior_summary.json"),
                {k: {"ok": v.get("ok"), "assertions": v.get("assertions"), "error": v.get("error")} for k, v in results.items()})
    sys.exit(0 if all(v.get("ok") for v in results.values()) else 1)


if __name__ == "__main__":
    main()
