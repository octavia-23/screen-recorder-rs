"""Send a global F9 keypress (VK_F9 = 0x78) through SendInput; fall back to keybd_event."""

import ctypes
import time
from ctypes import wintypes

VK_F9 = 0x78
KEYEVENTF_KEYUP = 0x0002

user32 = ctypes.windll.user32


class KEYBDINPUT(ctypes.Structure):
    _fields_ = [
        ("wVk", wintypes.WORD),
        ("wScan", wintypes.WORD),
        ("dwFlags", wintypes.DWORD),
        ("time", wintypes.DWORD),
        ("dwExtraInfo", ctypes.c_void_p),
    ]


class MOUSEINPUT(ctypes.Structure):
    _fields_ = [
        ("dx", wintypes.LONG),
        ("dy", wintypes.LONG),
        ("mouseData", wintypes.DWORD),
        ("dwFlags", wintypes.DWORD),
        ("time", wintypes.DWORD),
        ("dwExtraInfo", ctypes.c_void_p),
    ]


class HARDWAREINPUT(ctypes.Structure):
    _fields_ = [
        ("uMsg", wintypes.DWORD),
        ("wParamL", wintypes.WORD),
        ("wParamH", wintypes.WORD),
    ]


class _INPUTUNION(ctypes.Union):
    _fields_ = [("ki", KEYBDINPUT), ("mi", MOUSEINPUT), ("hi", HARDWAREINPUT)]


class INPUT(ctypes.Structure):
    _anonymous_ = ("u",)
    _fields_ = [("type", wintypes.DWORD), ("u", _INPUTUNION)]


INPUT_KEYBOARD = 1


def _send_key(vk, keyup):
    inp = INPUT()
    inp.type = INPUT_KEYBOARD
    inp.ki.wVk = vk
    inp.ki.wScan = 0
    inp.ki.dwFlags = KEYEVENTF_KEYUP if keyup else 0
    inp.ki.time = 0
    inp.ki.dwExtraInfo = None
    sent = user32.SendInput(1, ctypes.byref(inp), ctypes.sizeof(INPUT))
    if sent != 1:
        user32.keybd_event(vk, 0, KEYEVENTF_KEYUP if keyup else 0, 0)


def press_f9(hold_s=0.03):
    """Send F9 down, small hold, F9 up. Returns (t_down_wall, t_up_wall) in time.time() seconds."""
    _send_key(VK_F9, False)
    t_down = time.time()
    time.sleep(hold_s)
    _send_key(VK_F9, True)
    t_up = time.time()
    return t_down, t_up


if __name__ == "__main__":
    print(press_f9())
