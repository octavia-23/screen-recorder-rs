"""Small Win32 UI helpers for verifying the Recorder app (find window, click, screenshot, keys)."""

import ctypes
import time
from ctypes import wintypes

from PIL import ImageGrab

try:
    ctypes.windll.shcore.SetProcessDpiAwareness(2)
except Exception:
    try:
        ctypes.windll.user32.SetProcessDPIAware()
    except Exception:
        pass

user32 = ctypes.windll.user32

WM_CLOSE = 0x0010
WM_LBUTTONDOWN = 0x0201
WM_LBUTTONUP = 0x0202
SW_RESTORE = 9
MOUSEEVENTF_LEFTDOWN = 0x0002
MOUSEEVENTF_LEFTUP = 0x0004
VK_F9 = 0x78
VK_F10 = 0x79
KEYEVENTF_KEYUP = 0x0002


def find_window(title="Recorder", timeout=20.0, pid=None, exact=True):
    """Return hwnd of a visible top-level window matching title (and pid if given), or None."""
    WNDENUMPROC = ctypes.WINFUNCTYPE(ctypes.c_bool, wintypes.HWND, wintypes.LPARAM)
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        hits = []

        def cb(hwnd, lparam):
            if user32.IsWindowVisible(hwnd):
                n = user32.GetWindowTextLengthW(hwnd)
                if n > 0:
                    buf = ctypes.create_unicode_buffer(n + 1)
                    user32.GetWindowTextW(hwnd, buf, n + 1)
                    title_ok = (buf.value == title) if exact else (title in buf.value)
                    pid_ok = True
                    if pid is not None:
                        wpid = wintypes.DWORD(0)
                        user32.GetWindowThreadProcessId(hwnd, ctypes.byref(wpid))
                        pid_ok = wpid.value == pid
                    if title_ok and pid_ok:
                        hits.append(hwnd)
            return True

        user32.EnumWindows(WNDENUMPROC(cb), 0)
        if hits:
            return hits[0]
        time.sleep(0.05)
    return None


def window_rect(hwnd):
    r = wintypes.RECT()
    user32.GetWindowRect(hwnd, ctypes.byref(r))
    return (r.left, r.top, r.right, r.bottom)


def client_rect_screen(hwnd):
    r = wintypes.RECT()
    user32.GetClientRect(hwnd, ctypes.byref(r))
    pt = wintypes.POINT(0, 0)
    user32.ClientToScreen(hwnd, ctypes.byref(pt))
    return (pt.x, pt.y, pt.x + r.right, pt.y + r.bottom)


def foreground(hwnd):
    try:
        user32.ShowWindow(hwnd, SW_RESTORE)
        user32.BringWindowToTop(hwnd)
        user32.SetForegroundWindow(hwnd)
    except Exception:
        pass
    time.sleep(0.15)


def click(x, y, hold=0.05):
    user32.SetCursorPos(int(x), int(y))
    time.sleep(0.06)
    user32.mouse_event(MOUSEEVENTF_LEFTDOWN, 0, 0, 0, 0)
    time.sleep(hold)
    user32.mouse_event(MOUSEEVENTF_LEFTUP, 0, 0, 0, 0)
    time.sleep(0.12)


def click_client(hwnd, cx, cy, hold=0.05):
    l, t, _, _ = client_rect_screen(hwnd)
    click(l + cx, t + cy, hold)


def click_window_frac(hwnd, fx, fy, hold=0.05):
    l, t, r, b = window_rect(hwnd)
    click(l + (r - l) * fx, t + (b - t) * fy, hold)


def send_key(vk, hold=0.03):
    user32.keybd_event(vk, 0, 0, 0)
    t = time.time()
    time.sleep(hold)
    user32.keybd_event(vk, 0, KEYEVENTF_KEYUP, 0)
    return t


def press_f9():
    return send_key(VK_F9)


def press_f10():
    return send_key(VK_F10)


def post_wm_close(hwnd):
    t = time.time()
    user32.PostMessageW(hwnd, WM_CLOSE, 0, 0)
    return t


def screenshot(hwnd=None, path=None, rect=None):
    """Grab the window (or given rect) to a PNG; returns PIL image."""
    if rect is None:
        if hwnd is not None:
            rect = window_rect(hwnd)
        else:
            rect = (0, 0, user32.GetSystemMetrics(0), user32.GetSystemMetrics(1))
    im = ImageGrab.grab(bbox=tuple(int(v) for v in rect), all_screens=True)
    if path:
        im.save(path)
    return im
