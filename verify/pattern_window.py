"""Known asymmetric full-screen test pattern (topmost borderless Tk window) for orientation/color checks.

Quadrants (physical 1920x1080):
  top-left  RED     top-right GREEN
  bottom-left BLUE  bottom-right YELLOW
Asymmetric markers: WHITE square inside the top-left quadrant, BLACK square inside the top-right quadrant.
Any vertical flip, horizontal flip or R/B swap breaks the expected corner colors.
"""

import argparse
import ctypes
import json
import os
import time
import tkinter as tk

try:
    ctypes.windll.shcore.SetProcessDpiAwareness(2)
except Exception:
    try:
        ctypes.windll.user32.SetProcessDPIAware()
    except Exception:
        pass


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--ready-file", required=True)
    ap.add_argument("--w", type=int, default=1920)
    ap.add_argument("--h", type=int, default=1080)
    args = ap.parse_args()

    w, h = args.w, args.h
    root = tk.Tk()
    root.overrideredirect(True)
    root.attributes("-topmost", True)
    root.geometry("%dx%d+0+0" % (w, h))
    canvas = tk.Canvas(root, width=w, height=h, bg="black", highlightthickness=0, bd=0)
    canvas.pack()

    hw, hh = w // 2, h // 2
    canvas.create_rectangle(0, 0, hw, hh, fill="#FF0000", outline="")
    canvas.create_rectangle(hw, 0, w, hh, fill="#00FF00", outline="")
    canvas.create_rectangle(0, hh, hw, h, fill="#0000FF", outline="")
    canvas.create_rectangle(hw, hh, w, h, fill="#FFFF00", outline="")

    def sx(v):
        return int(round(v * w / 1920.0))

    def sy(v):
        return int(round(v * h / 1080.0))

    # asymmetric markers
    canvas.create_rectangle(sx(120), sy(120), sx(220), sy(220), fill="#FFFFFF", outline="")
    canvas.create_rectangle(sx(1700), sy(120), sx(1800), sy(220), fill="#000000", outline="")
    # labels (kept away from the sample points at 15.6%/84.4% x, 13.9%/86.1% y)
    f = ("Consolas", max(12, int(34 * h / 1080.0)), "bold")
    canvas.create_text(sx(480), sy(270), text="TL RED", fill="#000000", font=f)
    canvas.create_text(sx(1440), sy(270), text="TR GREEN", fill="#000000", font=f)
    canvas.create_text(sx(480), sy(810), text="BL BLUE", fill="#000000", font=f)
    canvas.create_text(sx(1440), sy(810), text="BR YELLOW", fill="#000000", font=f)

    state = {"hwnd": None, "phase": 0}
    user32 = ctypes.windll.user32

    # small moving ticker in the centre keeps the desktop updating so WGC delivers frames
    ticker = canvas.create_rectangle(sx(880), sy(530), sx(910), sy(550), fill="#FFFFFF", outline="")

    def animate():
        state["phase"] = (state["phase"] + 7) % 240
        x0 = sx(840 + state["phase"])
        canvas.coords(ticker, x0, sy(530), x0 + sx(30), sy(550))
        root.after(2, animate)

    def reassert():
        if state["hwnd"]:
            user32.SetWindowPos(state["hwnd"], -1, 0, 0, 0, 0, 0x0002 | 0x0001 | 0x0010)
        root.after(250, reassert)

    def write_ready():
        root.update_idletasks()
        root.update()
        try:
            state["hwnd"] = int(root.winfo_id())
        except Exception:
            pass
        tmp = args.ready_file + ".tmp"
        with open(tmp, "w", encoding="utf-8") as fh:
            json.dump({"w": w, "h": h, "pid": os.getpid(), "hwnd": state["hwnd"]}, fh)
        os.replace(tmp, args.ready_file)

    root.after(60, write_ready)
    root.after(300, reassert)
    root.after(50, animate)
    root.mainloop()


if __name__ == "__main__":
    main()
