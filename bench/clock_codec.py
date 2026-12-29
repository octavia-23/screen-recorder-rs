"""Shared layout + bit encoding for the bench clock window and its decoder.

Clock window contents (black background):
  * big text: raw epoch milliseconds and HH:MM:SS.mmm
  * a single horizontal row of squares:
      - 8 sync squares, pattern 1,0,1,0,1,0,1,0   (white=1, grey=0)
      - 32 data squares, LSB-first:
          bits  0..27 = epoch_ms & 0x0FFFFFFF   (7 hex nibbles, wraps every 2^28 ms ~ 3.1 days)
          bits 28..31 = CRC-4/ITU of those 28 bits
    The decoder resolves the 28 wrapped bits against a reference timestamp and checks the CRC.
"""

SYNC_PATTERN = [1, 0, 1, 0, 1, 0, 1, 0]
DATA_BITS = 32
MS_BITS = 28
CRC_BITS = 4
MS_WRAP = 1 << MS_BITS

SQ = 20
GAP = 5
PITCH = SQ + GAP
ROW_X = 20
ROW_Y = 112
WIN_W = ROW_X + (len(SYNC_PATTERN) + DATA_BITS) * PITCH - GAP + ROW_X
WIN_H = 180

ON_LEVEL = 255
OFF_LEVEL = 40
BG_LEVEL = 0
THRESHOLD = 128


def crc4(bits_value, nbits=MS_BITS):
    crc = 0
    for i in range(nbits - 1, -1, -1):
        bit = (bits_value >> i) & 1
        feedback = ((crc >> 3) & 1) ^ bit
        crc = (crc << 1) & 0xF
        if feedback:
            crc ^= 0x3
    return crc


def encode_row(epoch_ms):
    low = epoch_ms & (MS_WRAP - 1)
    crc = crc4(low)
    data = [(low >> i) & 1 for i in range(MS_BITS)] + [(crc >> i) & 1 for i in range(CRC_BITS)]
    return list(SYNC_PATTERN) + data


def decode_row(bits):
    """bits: 40 ints (8 sync + 32 data). Returns (ok, epoch_low_ms, reason)."""
    if len(bits) < len(SYNC_PATTERN) + DATA_BITS:
        return False, None, "short row"
    if bits[:len(SYNC_PATTERN)] != list(SYNC_PATTERN):
        return False, None, "sync mismatch: %s" % (bits[:len(SYNC_PATTERN)],)
    data = bits[len(SYNC_PATTERN):len(SYNC_PATTERN) + DATA_BITS]
    low = 0
    for i in range(MS_BITS):
        low |= (data[i] & 1) << i
    crc = 0
    for i in range(CRC_BITS):
        crc |= (data[MS_BITS + i] & 1) << i
    want = crc4(low)
    if crc != want:
        return False, None, "crc mismatch got %d want %d (low28=%d)" % (crc, want, low)
    return True, low, "ok"


def resolve_epoch_ms(low_ms, ref_ms):
    """Pick the epoch ms congruent to low_ms (mod 2^28) closest to ref_ms."""
    k = round((ref_ms - low_ms) / MS_WRAP)
    return int(k * MS_WRAP + low_ms)


def geometry_record(win_x, win_y, screen_w, screen_h):
    return {
        "win_x": win_x,
        "win_y": win_y,
        "win_w": WIN_W,
        "win_h": WIN_H,
        "screen_w": screen_w,
        "screen_h": screen_h,
        "row_x": ROW_X,
        "row_y": ROW_Y,
        "sq": SQ,
        "gap": GAP,
        "pitch": PITCH,
        "nsync": len(SYNC_PATTERN),
        "sync": list(SYNC_PATTERN),
        "ndata": DATA_BITS,
        "ms_bits": MS_BITS,
        "crc_bits": CRC_BITS,
        "on_level": ON_LEVEL,
        "off_level": OFF_LEVEL,
        "threshold": THRESHOLD,
    }
