"""Decode the bench clock squares from a video frame image.

Handles frames that are vertically flipped (row y -> H-1-y, the classic
ID3D11Texture2D / DIB orientation bug) and optional resolution scaling.

CLI:
  python clock_decode.py IMAGE --geometry-json GEO.json --ref-ms 1798581127123
  python clock_decode.py --self-test
"""

import argparse
import json
import os
import sys

from PIL import Image, ImageDraw, ImageOps

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import clock_codec as cc  # noqa: E402


def _sample_bits(img_gray, geo, flip_y, fw, fh, sw, sh):
    sq = geo["sq"]
    pitch = geo["pitch"]
    half = max(1, sq // 4)
    n = geo["nsync"] + geo["ndata"]
    wx, wy = geo["win_x"], geo["win_y"]
    rx, ry = geo["row_x"], geo["row_y"]
    sx = fw / float(sw)
    sy = fh / float(sh)
    bits = []
    levels = []
    for i in range(n):
        cx_abs = wx + rx + i * pitch + sq / 2.0
        cy_abs = wy + ry + sq / 2.0
        cx = cx_abs * sx
        cy = cy_abs * sy
        if flip_y:
            cy = fh - 1 - cy
        x0 = int(round(cx)) - half
        y0 = int(round(cy)) - half
        x1 = x0 + 2 * half + 1
        y1 = y0 + 2 * half + 1
        box = (max(0, x0), max(0, y0), min(fw, x1), min(fh, y1))
        crop = img_gray.crop(box)
        px = crop.tobytes()
        mean = sum(px) / float(len(px)) if px else 0.0
        levels.append(round(mean, 1))
        bits.append(1 if mean >= geo.get("threshold", cc.THRESHOLD) else 0)
    return bits, levels


def decode_image(img, geo, ref_ms):
    """img: PIL Image (any mode). Returns dict with ok, epoch_ms, orientation, details."""
    fw, fh = img.size
    gray = img.convert("L")
    sw, sh = geo["screen_w"], geo["screen_h"]
    attempts = []
    for flip in (False, True):
        bits, levels = _sample_bits(gray, geo, flip, fw, fh, sw, sh)
        ok, low, reason = cc.decode_row(bits)
        attempts.append({
            "orientation": "vflipped" if flip else "normal",
            "ok": ok,
            "reason": reason,
            "low28": low,
            "bits": "".join(str(b) for b in bits),
            "levels": levels,
        })
        if ok:
            epoch_ms = cc.resolve_epoch_ms(low, ref_ms)
            return {
                "ok": True,
                "clock_ms": epoch_ms,
                "low28_ms": low,
                "orientation": "vflipped" if flip else "normal",
                "crc_ok": True,
                "sync_ok": True,
                "frame_w": fw,
                "frame_h": fh,
                "attempts": attempts,
            }
    return {"ok": False, "clock_ms": None, "orientation": None, "crc_ok": False, "sync_ok": False,
            "frame_w": fw, "frame_h": fh, "attempts": attempts}


def decode_file(path, geo, ref_ms):
    with Image.open(path) as im:
        im.load()
        return decode_image(im, geo, ref_ms)


def _self_test():
    geo = cc.geometry_record(40, 40, 1920, 1080)
    ok_all = True
    for epoch_ms in (1798581127123, 1798581127999, 0x0FFFFFFF + 1000, 123456789):
        for size in ((1920, 1080), (1280, 720)):
            for flip in (False, True):
                im = Image.new("RGB", size, (0, 0, 0))
                d = ImageDraw.Draw(im)
                bits = cc.encode_row(epoch_ms)
                # full-res reference geometry, scaled like the real decoder does
                sx = size[0] / 1920.0
                sy = size[1] / 1080.0
                for i, b in enumerate(bits):
                    x0 = (geo["win_x"] + geo["row_x"] + i * geo["pitch"]) * sx
                    y0 = (geo["win_y"] + geo["row_y"]) * sy
                    col = (255, 255, 255) if b else (40, 40, 40)
                    d.rectangle([x0, y0, x0 + geo["sq"] * sx - 1, y0 + geo["sq"] * sy - 1], fill=col)
                if flip:
                    im = ImageOps.flip(im)
                res = decode_image(im, geo, epoch_ms + 500)
                good = res["ok"] and res["clock_ms"] == epoch_ms and res["orientation"] == ("vflipped" if flip else "normal")
                ok_all = ok_all and good
                if not good:
                    print("FAIL", epoch_ms, size, flip, res.get("attempts"))
    # corrupted row must fail crc
    geo = cc.geometry_record(40, 40, 1920, 1080)
    im = Image.new("RGB", (1920, 1080), (0, 0, 0))
    d = ImageDraw.Draw(im)
    bits = cc.encode_row(1798581127123)
    bits[10] ^= 1
    for i, b in enumerate(bits):
        x0 = geo["win_x"] + geo["row_x"] + i * geo["pitch"]
        y0 = geo["win_y"] + geo["row_y"]
        d.rectangle([x0, y0, x0 + geo["sq"] - 1, y0 + geo["sq"] - 1], fill=(255, 255, 255) if b else (40, 40, 40))
    res = decode_image(im, geo, 1798581127123)
    good = (not res["ok"])
    ok_all = ok_all and good
    if not good:
        print("FAIL corrupted row accepted", res)
    print("self-test:", "PASS" if ok_all else "FAIL")
    return ok_all


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("image", nargs="?")
    ap.add_argument("--geometry-json")
    ap.add_argument("--ref-ms", type=int)
    ap.add_argument("--self-test", action="store_true")
    args = ap.parse_args()
    if args.self_test:
        sys.exit(0 if _self_test() else 1)
    with open(args.geometry_json, "r", encoding="utf-8") as f:
        geo = json.load(f)
    res = decode_file(args.image, geo, args.ref_ms or int(__import__("time").time() * 1000))
    print(json.dumps({k: v for k, v in res.items() if k != "attempts"}, indent=2))
    sys.exit(0 if res["ok"] else 1)


if __name__ == "__main__":
    main()
