"""Collect verification deliverables into the Captain artifacts handoff folder."""

import os
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import common as C  # noqa: E402

ART = C.ARTIFACTS
RES = C.RESULTS_DIR


def copy(src, dst):
    if not os.path.exists(src):
        return False
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    shutil.copy2(src, dst)
    return True


def main():
    os.makedirs(ART, exist_ok=True)
    # scripts + diff
    sdir = os.path.join(ART, "scripts")
    for f in ["measure_verify.py", "common.py", "win_ui.py", "run_matrix.py", "verify_orientation.py",
              "verify_behavior.py", "pattern_window.py", "check_matrix.py", "collect_artifacts.py"]:
        copy(os.path.join(HERE, f), os.path.join(sdir, f))
    p = subprocess.run(["diff", "-u", os.path.join(C.BENCH, "measure.py"), os.path.join(HERE, "measure_verify.py")],
                       capture_output=True, text=True)
    with open(os.path.join(sdir, "measure_verify.diff"), "w", encoding="utf-8") as f:
        f.write(p.stdout)

    # top-level results
    for f in ["matrix.json", "matrix.md", "runs_index.json", "behavior_summary.json", "orientation_summary.json",
              "settings_backup_orig.ini", "unique_content_mpdecimate.json", "baseline_checks.json"]:
        copy(os.path.join(RES, f), os.path.join(ART, f))
    copy(os.path.join(C.SCRATCH, "exe_hashes_start.txt"), os.path.join(ART, "exe_hashes_start.txt"))

    # per-run results
    run_dirs = [d for d in os.listdir(RES) if os.path.isdir(os.path.join(RES, d))]
    for d in sorted(run_dirs):
        src = os.path.join(RES, d)
        dst = os.path.join(ART, "runs", d)
        for f in ["result.json", "stats.json", "last_frame.png", "before_close.png", "ui_default.png",
                  "ui_changed.png", "ui_restarted.png", "ui_recording_persisted.png", "ui_default_display.png",
                  "display_row.png", "recent_after_record.png", "recent_band.png", "clock_ready.json"]:
            copy(os.path.join(src, f), os.path.join(dst, f))
        for f in os.listdir(src):
            if d == "behavior-pause" and f.startswith("frame_t") and f.endswith(".png"):
                # keep the frames that straddle the pause splice (2.2s, 2.7s, 3.1s, 3.5s)
                if any(k in f for k in ("t2.20", "t2.70", "t3.10", "t3.50")):
                    copy(os.path.join(src, f), os.path.join(dst, f))
            if d.startswith("orientation-") and f == "frame.png":
                copy(os.path.join(src, f), os.path.join(dst, "frame.png"))
    print("artifacts collected ->", ART)


if __name__ == "__main__":
    main()
