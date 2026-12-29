"""Always-on-top borderless bench clock window (runs as its own process).

Usage: python clockwin.py --ready-file PATH [--x 40 --y 40] [--interval-ms 1]

When the window is mapped it writes a JSON geometry descriptor to --ready-file.
The window shows a big ms-resolution wall clock and a row of squares encoding
epoch ms (see clock_codec.py). Close it by terminating the process.
"""

import argparse
import ctypes
import json
import os
import sys
import time
import tkinter as tk

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import clock_codec as cc  # noqa: E402


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--ready-file", required=True)
    ap.add_argument("--x", type=int, default=40)
    ap.add_argument("--y", type=int, default=40)
    ap.add_argument("--interval-ms", type=int, default=1)
    args = ap.parse_args()

    try:
        ctypes.windll.shcore.SetProcessDpiAwareness(2)
    except Exception:
        try:
            ctypes.windll.user32.SetProcessDPIAware()
        except Exception:
            pass

    screen_w = ctypes.windll.user32.GetSystemMetrics(0)
    screen_h = ctypes.windll.user32.GetSystemMetrics(1)

    root = tk.Tk()
    root.overrideredirect(True)
    root.attributes("-topmost", True)
    root.configure(bg="black")
    root.geometry("%dx%d+%d+%d" % (cc.WIN_W, cc.WIN_H, args.x, args.y))
    canvas = tk.Canvas(root, width=cc.WIN_W, height=cc.WIN_H, bg="black", highlightthickness=0, bd=0)
    canvas.pack()

    ms_font = ("Consolas", 46, "bold")
    time_font = ("Consolas", 30, "bold")
    ms_text = canvas.create_text(16, 10, anchor="nw", fill="white", font=ms_font, text="0")
    time_text = canvas.create_text(16, 74, anchor="nw", fill="white", font=time_font, text="00:00:00.000")

    n_sq = len(cc.SYNC_PATTERN) + cc.DATA_BITS
    rects = []
    for i in range(n_sq):
        x0 = cc.ROW_X + i * cc.PITCH
        y0 = cc.ROW_Y
        rects.append(canvas.create_rectangle(x0, y0, x0 + cc.SQ, y0 + cc.SQ, fill="black", outline=""))
    canvas.create_text(cc.ROW_X, cc.ROW_Y - 6, anchor="sw", fill="#808080", font=("Consolas", 11),
                       text="clock row: sync 8 + LSB-first epoch-ms low28 + crc4 (white=1 grey=0)")

    state = {"last_ms": None, "ticks": 0, "t_first": None, "t_last": None, "hwnd": None}

    try:
        root.update_idletasks()
        state["hwnd"] = int(root.winfo_id())
    except Exception:
        pass
    user32 = ctypes.windll.user32
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOACTIVATE = 0x0002, 0x0001, 0x0010
    HWND_TOPMOST = -1
    topmost_tick = {"last": 0}

    def reassert_topmost():
        if not state["hwnd"]:
            return
        user32.SetWindowPos(state["hwnd"], HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE)

    def tick():
        now_ns = time.time_ns()
        ms = now_ns // 1_000_000
        if ms != state["last_ms"]:
            state["last_ms"] = ms
            bits = cc.encode_row(ms)
            for i, b in enumerate(bits):
                canvas.itemconfigure(rects[i], fill="#FFFFFF" if b else "#282828")
            canvas.itemconfigure(ms_text, text="%d" % ms)
            s, rem = divmod(ms, 1000)
            h, rem = divmod(s, 3600)
            m, sec = divmod(rem, 60)
            canvas.itemconfigure(time_text, text="%02d:%02d:%02d.%03d" % (h % 24, m, sec, rem))
        state["ticks"] += 1
        if state["t_first"] is None:
            state["t_first"] = now_ns
        state["t_last"] = now_ns
        if now_ns - topmost_tick["last"] > 250_000_000:
            topmost_tick["last"] = now_ns
            reassert_topmost()
        root.after(args.interval_ms, tick)

    def write_ready():
        root.update_idletasks()
        root.update()
        geo = cc.geometry_record(args.x, args.y, screen_w, screen_h)
        geo["pid"] = os.getpid()
        geo["winfo_rootx"] = root.winfo_rootx()
        geo["winfo_rooty"] = root.winfo_rooty()
        geo["winfo_width"] = root.winfo_width()
        geo["winfo_height"] = root.winfo_height()
        tmp = args.ready_file + ".tmp"
        with open(tmp, "w", encoding="utf-8") as f:
            json.dump(geo, f)
        os.replace(tmp, args.ready_file)

    tick()
    root.after(60, write_ready)
    root.mainloop()


if __name__ == "__main__":
    main()
