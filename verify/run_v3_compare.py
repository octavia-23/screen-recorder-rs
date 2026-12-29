"""Side-by-side v2 vs v3 benchmark + quality probe runner.

Usage:
  python verify/run_v3_compare.py --exe <path> --tag v2-baseline --suite baseline
  python verify/run_v3_compare.py --exe <path> --tag v3-candidate --suite full
"""

import argparse
import datetime as dt
import json
import os
import shutil
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import common as C  # noqa: E402
import video_probe as vp  # noqa: E402


def spec(res="1080p", fps=144, bitrate=25, codec="H264", cursor="true", sysaudio="true",
         mic="false", dur=6, stress=False, saved_timeout=120, max_ws=7000):
    args = [
        "--duration", str(dur),
        "--resolution", res,
        "--fps", str(fps),
        "--bitrate", str(bitrate),
        "--codec", codec,
        "--cursor", cursor,
        "--system-audio", sysaudio,
        "--microphone", mic,
        "--saved-timeout", str(saved_timeout),
    ]
    if stress:
        args += ["--stress", "--max-app-ws-mb", str(max_ws)]
    return args


BASELINE_RUNS = [
    ("quiet-1080p144", spec(dur=12)),
    ("stress-1080p144", spec(dur=15, stress=True, saved_timeout=120)),
    ("fps-60", spec(fps=60, dur=6)),
    ("fps-120", spec(fps=120, dur=6)),
    ("preset-720p-144", spec(res="720p", fps=144, dur=6)),
    ("preset-1440p-60", spec(res="1440p", fps=60, dur=6)),
]

EXTRA_V3_RUNS = [
    ("fps-30", spec(fps=30, dur=6)),
    ("fps-144", spec(fps=144, dur=6)),
    ("bitrate-25", spec(fps=60, bitrate=25, dur=6, stress=True)),
    ("bitrate-50", spec(fps=60, bitrate=50, dur=6, stress=True)),
    ("codec-hevc-1080p144", spec(res="1080p", fps=144, bitrate=25, codec="HEVC", dur=6)),
    ("preset-2160p-60", spec(res="2160p", fps=60, dur=6)),
]


def mpdecimate_unique(path, duration):
    p = subprocess.run(
        ["ffmpeg", "-hide_banner", "-nostdin", "-i", path, "-an", "-sn",
         "-vf", "mpdecimate=hi=64*12:lo=64*5:frac=0.33,showinfo",
         "-loglevel", "info", "-f", "null", "-"],
        capture_output=True, text=True, timeout=600, encoding="utf-8", errors="replace",
    )
    kept = sum(1 for ln in p.stderr.splitlines() if "showinfo" in ln and "pts_time" in ln)
    return {
        "rc": p.returncode,
        "unique_frames": kept,
        "unique_fps": round(kept / duration, 2) if duration and duration > 0 else None,
    }


def probe_video_details(path):
    info = vp.ffprobe_json(path, timeout=15)
    if not info:
        return {}
    fmt = info.get("format", {})
    v = next((s for s in info.get("streams", []) if s.get("codec_type") == "video"), {})
    a = next((s for s in info.get("streams", []) if s.get("codec_type") == "audio"), None)
    vdur = float(v.get("duration") or fmt.get("duration") or 0.0)
    nb = int(v.get("nb_frames") or 0)
    vbr = v.get("bit_rate")
    out = {
        "format_duration": round(float(fmt.get("duration") or 0.0), 4),
        "size_mb": round(os.path.getsize(path) / 1048576.0, 2) if os.path.exists(path) else None,
        "codec_name": v.get("codec_name"),
        "profile": v.get("profile"),
        "level": v.get("level"),
        "pix_fmt": v.get("pix_fmt"),
        "color_space": v.get("color_space"),
        "color_transfer": v.get("color_transfer"),
        "color_primaries": v.get("color_primaries"),
        "color_range": v.get("color_range"),
        "width": v.get("width"),
        "height": v.get("height"),
        "avg_frame_rate": v.get("avg_frame_rate"),
        "r_frame_rate": v.get("r_frame_rate"),
        "nb_frames": nb,
        "video_duration": round(vdur, 4),
        "output_fps": round(nb / vdur, 2) if vdur > 0 else None,
        "bit_rate_bps": int(vbr) if vbr else None,
        "bit_rate_mbps": round(int(vbr) / 1e6, 2) if vbr else None,
        "has_b_frames": v.get("has_b_frames"),
        "gop_frames": _probe_gop(path),
        "audio": None if not a else {
            "codec_name": a.get("codec_name"),
            "sample_rate": a.get("sample_rate"),
            "channels": a.get("channels"),
            "bit_rate": a.get("bit_rate"),
            "duration": a.get("duration"),
        },
    }
    if vdur > 0:
        out["unique"] = mpdecimate_unique(path, vdur)
    out["decode"] = vp.decode_check(path, timeout=300)
    return out


def _probe_gop(path):
    rc, out, _ = vp.run_cmd(
        ["ffprobe", "-v", "error", "-select_streams", "v:0",
         "-show_entries", "packet=pts_time,flags",
         "-of", "csv=p=0", path],
        timeout=30,
    )
    if rc != 0:
        return None
    keys = []
    for ln in out.splitlines():
        parts = [p.strip() for p in ln.strip().split(",")]
        if len(parts) >= 2 and "K" in parts[1]:
            try:
                keys.append(float(parts[0]))
            except ValueError:
                pass
    if len(keys) < 2:
        return {"keyframe_count": len(keys), "avg_gop_s": None}
    diffs = [keys[i + 1] - keys[i] for i in range(len(keys) - 1)]
    return {"keyframe_count": len(keys), "avg_gop_s": round(sum(diffs) / len(diffs), 3)}


def format_row(name, rec):
    if not rec.get("ok"):
        return "%s: FAILED %s" % (name, rec.get("errors"))
    m = rec.get("memory", {})
    f = rec.get("finalize", {})
    p = rec.get("probe", {})
    u = p.get("unique") or {}
    dc = p.get("decode") or {}
    st = rec.get("stats") or {}
    gop = (p.get("gop_frames") or {}).get("avg_gop_s")
    return (
        "%s: WS=%.1fMB priv=%.1fMB stop=%.3fs | %s %s %dx%d %s B=%s gop=%ss | "
        "c=%s/%s/%s r=%s | br=%sMbps | fps=%s uniq=%s | "
        "cap/enc/drop/pace=%s/%s/%s/%s | decErr=%s | info=%s"
        % (
            name,
            m.get("peak_working_set_mb", -1),
            m.get("peak_private_mb", -1),
            f.get("stop_to_saved_s", -1),
            p.get("codec_name"),
            p.get("profile"),
            p.get("width") or 0,
            p.get("height") or 0,
            p.get("pix_fmt"),
            p.get("has_b_frames"),
            gop,
            p.get("color_space"),
            p.get("color_transfer"),
            p.get("color_primaries"),
            p.get("color_range"),
            p.get("bit_rate_mbps"),
            p.get("output_fps"),
            u.get("unique_fps"),
            st.get("captured_frames"),
            st.get("encoded_frames"),
            st.get("dropped_frames"),
            st.get("paced_skips"),
            dc.get("error_count"),
            st.get("encoder_info") or "n/a",
        )
    )


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--exe", required=True)
    ap.add_argument("--tag", required=True)
    ap.add_argument("--suite", choices=["baseline", "full"], default="baseline")
    ap.add_argument("--only", default="")
    ap.add_argument("--force", action="store_true")
    args = ap.parse_args()

    exe = os.path.abspath(args.exe)
    assert os.path.exists(exe), "exe not found: %s" % exe
    exe_sha = C.sha256_file(exe)

    runs = list(BASELINE_RUNS)
    if args.suite == "full":
        runs += EXTRA_V3_RUNS
    prefixes = [p.strip() for p in args.only.split(",") if p.strip()]
    if prefixes:
        runs = [(n, a) for n, a in runs if any(n.startswith(p) for p in prefixes)]

    results_root = os.path.join(C.RESULTS_DIR, args.tag)
    recordings_root = os.path.join(C.RECORDINGS_DIR, args.tag)
    os.makedirs(results_root, exist_ok=True)
    os.makedirs(recordings_root, exist_ok=True)

    settings_backup = os.path.join(results_root, "settings_orig.ini")
    if os.path.exists(C.SETTINGS_PATH) and not os.path.exists(settings_backup):
        shutil.copy2(C.SETTINGS_PATH, settings_backup)

    print("tag=%s exe=%s sha256=%s suite=%s runs=%d" % (args.tag, exe, exe_sha[:12], args.suite, len(runs)), flush=True)
    C.kill_recorders()

    summary = {
        "tag": args.tag,
        "exe": exe,
        "exe_sha256": exe_sha,
        "suite": args.suite,
        "generated_at": dt.datetime.now(dt.timezone.utc).isoformat(),
        "runs": {},
    }
    summary_path = os.path.join(results_root, "summary.json")
    if os.path.exists(summary_path) and not args.force:
        prev = C.load_json(summary_path)
        if prev and prev.get("exe_sha256") == exe_sha:
            summary["runs"] = prev.get("runs", {})

    try:
        for name, extra in runs:
            run_dir = os.path.join(results_root, name)
            res_path = os.path.join(run_dir, "result.json")
            stats_path = os.path.join(run_dir, "stats.json")
            os.makedirs(run_dir, exist_ok=True)
            if os.path.exists(stats_path):
                os.remove(stats_path)
            env = os.environ.copy()
            env["RECORDER_STATS_PATH"] = stats_path
            cmd = [
                sys.executable,
                os.path.join(C.BENCH, "measure.py"),
                "--exe", exe,
                "--run", name,
                "--results-dir", results_root,
                "--recordings-dir", recordings_root,
            ] + extra
            t0 = time.time()
            with open(os.path.join(run_dir, "harness_stdout.log"), "w", encoding="utf-8") as lf:
                p = subprocess.run(cmd, env=env, stdout=lf, stderr=subprocess.STDOUT)
            result = C.load_json(res_path) or {}
            stats = C.load_json(stats_path) or {}
            rec_path = result.get("recording_path") or result.get("recording") or result.get("output", {}).get("path")
            probe = {}
            if rec_path and os.path.exists(rec_path):
                probe = probe_video_details(rec_path)
            rec = {
                "ok": bool(result.get("ok")),
                "rc": p.returncode,
                "elapsed_s": round(time.time() - t0, 2),
                "errors": result.get("errors"),
                "recording": rec_path,
                "memory": result.get("memory", {}),
                "finalize": result.get("finalize", {}),
                "last_frame": result.get("last_frame", {}),
                "stress": result.get("stress", {}),
                "system_load": result.get("system_load", {}),
                "stats": stats,
                "probe": probe,
            }
            summary["runs"][name] = rec
            C.save_json(summary_path, summary)
            print("[%s] %s (%.1fs)" % (dt.datetime.now().strftime("%H:%M:%S"), format_row(name, rec), time.time() - t0), flush=True)
            C.kill_recorders(verbose=False)
            for s in C.stray_processes():
                if s["name"].lower().startswith(("ffplay", "clockwin")):
                    try:
                        __import__("psutil").Process(s["pid"]).kill()
                    except Exception:
                        pass
            time.sleep(0.4)
    finally:
        if os.path.exists(settings_backup):
            shutil.copy2(settings_backup, C.SETTINGS_PATH)
        C.kill_recorders(verbose=False)

    print("done ->", summary_path, flush=True)


if __name__ == "__main__":
    main()
