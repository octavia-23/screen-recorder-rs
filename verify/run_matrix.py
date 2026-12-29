"""Run the v1 performance + feature/quality matrix through bench/measure.py.

Usage:
  python verify/run_matrix.py [--only PREFIX[,PREFIX...]] [--force]

Every run uses the frozen v1 exe, writes results to verify/results/<run>/ and moves its
recording to `verify/results/work/verify-recordings/<run>/` (override with `RECORDER_VERIFY_WORK`).
RECORDER_STATS_PATH is set per run so the app's stats JSON lands in the run folder.
"""

import argparse
import datetime as dt
import json
import os
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import common as C  # noqa: E402

BASE = ["--resolution", "1080p", "--fps", "144", "--bitrate", "25", "--codec", "H264",
        "--cursor", "true", "--system-audio", "true", "--microphone", "false"]


def spec(res="1080p", fps=144, bitrate=25, codec="H264", cursor="true", sysaudio="true",
         mic="false", dur=5, stress=False, saved_timeout=180, max_ws=7000):
    args = ["--duration", str(dur), "--resolution", res, "--fps", str(fps), "--bitrate", str(bitrate),
            "--codec", codec, "--cursor", cursor, "--system-audio", sysaudio, "--microphone", mic,
            "--saved-timeout", str(saved_timeout)]
    if stress:
        args += ["--stress", "--max-app-ws-mb", str(max_ws)]
    return args


RUNS = [
    ("quiet-01", spec(dur=20)),
    ("quiet-02", spec(dur=20)),
    ("quiet-03", spec(dur=20)),
    ("stress-01", spec(dur=30, stress=True, saved_timeout=120)),
    ("stress-02", spec(dur=30, stress=True, saved_timeout=120)),
    # presets
    ("preset-native-144", spec(res="Native", dur=6)),
    ("preset-1080p-144", spec(res="1080p", dur=6)),
    ("preset-720p-144", spec(res="720p", dur=6)),
    ("preset-480p-144", spec(res="480p", dur=6)),
    ("preset-1440p-60", spec(res="1440p", fps=60, dur=6)),
    ("preset-2160p-60", spec(res="2160p", fps=60, dur=6)),
    ("preset-2160p-144", spec(res="2160p", fps=144, dur=5, saved_timeout=180)),
    # fps at 1080p H264
    ("fps-30", spec(fps=30, dur=5)),
    ("fps-60", spec(fps=60, dur=5)),
    ("fps-120", spec(fps=120, dur=5)),
    ("fps-144", spec(fps=144, dur=5)),
    # bitrate (1080p60 high-motion muted stress content so the rate control has entropy to spend)
    ("bitrate-10", spec(fps=60, bitrate=10, dur=5, stress=True)),
    ("bitrate-25", spec(fps=60, bitrate=25, dur=5, stress=True)),
    ("bitrate-50", spec(fps=60, bitrate=50, dur=5, stress=True)),
    ("bitrate-100", spec(fps=60, bitrate=100, dur=5, stress=True)),
    # codecs
    ("codec-h264-1080p144", spec(res="1080p", fps=144, codec="H264", dur=5)),
    ("codec-hevc-1080p144", spec(res="1080p", fps=144, codec="HEVC", dur=6)),
    ("codec-h264-720p60", spec(res="720p", fps=60, codec="H264", dur=5)),
    ("codec-hevc-720p60", spec(res="720p", fps=60, codec="HEVC", dur=5)),
    # audio
    ("audio-off", spec(sysaudio="false", mic="false", dur=5)),
    ("audio-on", spec(sysaudio="true", mic="false", dur=5)),
    ("audio-mic", spec(sysaudio="false", mic="true", dur=5)),
    ("audio-mix", spec(sysaudio="true", mic="true", dur=5)),
    # cursor
    ("cursor-off", spec(cursor="false", sysaudio="true", mic="false", dur=5)),
]


def summarize(run, result, stats):
    if not result:
        return "%s: NO RESULT" % run
    if not result.get("ok"):
        return "%s: FAILED %s" % (run, result.get("errors"))
    m = result.get("memory", {})
    o = result.get("output", {})
    f = result.get("finalize", {})
    lf = result.get("last_frame", {})
    dc = result.get("decode_check") or {}
    st = stats or {}
    return ("%s: peakWS=%.1fMB growth=%sMB stop=%.3fs mtime=%.3fs overrun=%sms fps=%s frames=%s dur=%s "
            "size=%.1fMB decErr=%s | stats captured=%s encoded=%s dropped=%s qmax=%s join=%.1fms fin=%.1fms | "
            "sysCPU=%s%% availMin=%sMB" % (
                run, m.get("peak_working_set_mb", -1), m.get("ws_growth_5s_to_20s_mb"),
                f.get("stop_to_saved_s", -1), f.get("stop_to_file_mtime_s", -1),
                lf.get("capture_overrun_ms"), o.get("output_fps"), o.get("nb_frames"), o.get("duration_s"),
                o.get("size_mb", -1), dc.get("error_count"),
                st.get("captured_frames"), st.get("encoded_frames"), st.get("dropped_frames"),
                st.get("queue_max_depth"), st.get("stop_request_to_capture_joined_ms", -1),
                st.get("finalize_ms", -1),
                (result.get("system_load") or {}).get("sys_cpu_pct_mean"),
                (result.get("system_load") or {}).get("sys_avail_mb_min")))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--only", default="", help="comma-separated run-name prefixes")
    ap.add_argument("--force", action="store_true")
    args = ap.parse_args()
    prefixes = [p.strip() for p in args.only.split(",") if p.strip()]

    assert C.sha256_file(C.EXE_V1) == C.V1_SHA256, "frozen v1 exe hash mismatch"
    os.makedirs(C.RESULTS_DIR, exist_ok=True)
    if not os.path.exists(C.ORIG_SETTINGS_BACKUP):
        C.backup_settings("orig")
    C.kill_recorders()

    index = []
    for name, extra in RUNS:
        if prefixes and not any(name.startswith(p) for p in prefixes):
            continue
        run_dir = os.path.join(C.RESULTS_DIR, name)
        res_path = os.path.join(run_dir, "result.json")
        if os.path.exists(res_path) and not args.force:
            r = C.load_json(res_path)
            if r and r.get("ok"):
                print("skip (already ok): %s" % name, flush=True)
                index.append({"run": name, "ok": True, "skipped": True})
                continue
        os.makedirs(run_dir, exist_ok=True)
        stats_path = os.path.join(run_dir, "stats.json")
        if os.path.exists(stats_path):
            os.remove(stats_path)
        env = os.environ.copy()
        env["RECORDER_STATS_PATH"] = stats_path
        cmd = [sys.executable, os.path.join(C.BENCH, "measure.py"),
               "--exe", C.EXE_V1, "--run", name,
               "--results-dir", C.RESULTS_DIR, "--recordings-dir", C.RECORDINGS_DIR] + extra
        t0 = time.time()
        log_path = os.path.join(run_dir, "harness_stdout.log")
        with open(log_path, "w", encoding="utf-8") as lf:
            p = subprocess.run(cmd, env=env, stdout=lf, stderr=subprocess.STDOUT)
        result = C.load_json(res_path)
        stats = C.load_json(stats_path)
        line = summarize(name, result, stats)
        print("[%s] %s (%.1fs, rc=%s)" % (dt.datetime.now().strftime("%H:%M:%S"), line, time.time() - t0, p.returncode), flush=True)
        index.append({"run": name, "ok": bool(result and result.get("ok")), "rc": p.returncode,
                      "elapsed_s": round(time.time() - t0, 1), "summary": line})
        # make sure no recorder/ffplay/clock survives between runs
        C.kill_recorders(verbose=False)
        strays = [s for s in C.stray_processes() if s["name"].lower().startswith(("ffplay", "clockwin"))]
        for s in strays:
            try:
                psutil_proc = __import__("psutil").Process(s["pid"])
                psutil_proc.kill()
            except Exception:
                pass
        C.save_json(os.path.join(C.RESULTS_DIR, "runs_index.json"), index)
        time.sleep(0.5)
    C.save_json(os.path.join(C.RESULTS_DIR, "runs_index.json"), index)
    print("done; strays:", C.stray_processes())


if __name__ == "__main__":
    main()
