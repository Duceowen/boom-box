#!/usr/bin/env python3
import struct
import zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parent
SIZES = (16, 24, 32, 48, 64, 128, 256)


def chunk(kind, data):
    return (
        struct.pack(">I", len(data))
        + kind
        + data
        + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF)
    )


def png(size):
    scale = 4
    canvas = size * scale
    pixels = bytearray(canvas * canvas * 4)
    for y in range(canvas):
        for x in range(canvas):
            px = (x + 0.5) / scale
            py = (y + 0.5) / scale
            dx = px - size / 2
            dy = py - size / 2
            radius = size * 0.1875
            qx = max(abs(dx) - (size / 2 - radius), 0.0)
            qy = max(abs(dy) - (size / 2 - radius), 0.0)
            if qx * qx + qy * qy > radius * radius:
                continue
            i = (y * canvas + x) * 4
            pixels[i : i + 4] = bytes((20, 24, 28, 255))
            nx = (px - size / 2) / (size * 0.34375)
            ny = (py - size * 0.4375) / (size * 0.28125)
            edge = abs(abs(nx) * 0.9 + 0.15 - ny)
            if -0.2 < ny < 0.85 and edge < 0.16:
                pixels[i : i + 4] = bytes((70, 224, 122, 255))
    rows = bytearray()
    for y in range(size):
        rows.append(0)
        for x in range(size):
            sx = x * scale
            sy = y * scale
            sums = [0, 0, 0, 0]
            for yy in range(sy, sy + scale):
                for xx in range(sx, sx + scale):
                    i = (yy * canvas + xx) * 4
                    for c in range(4):
                        sums[c] += pixels[i + c]
            rows.extend(value // (scale * scale) for value in sums)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0))
        + chunk(b"IDAT", zlib.compress(bytes(rows), 9))
        + chunk(b"IEND", b"")
    )


def main():
    images = [png(size) for size in SIZES]
    header = struct.pack("<HHH", 0, 1, len(images))
    offset = 6 + 16 * len(images)
    entries = bytearray()
    for size, image in zip(SIZES, images):
        entries.extend(
            struct.pack(
                "<BBBBHHII",
                size if size < 256 else 0,
                size if size < 256 else 0,
                0,
                0,
                1,
                32,
                len(image),
                offset,
            )
        )
        offset += len(image)
    (ROOT / "boombox.ico").write_bytes(header + entries + b"".join(images))
    (ROOT / "boombox.png").write_bytes(images[-1])


if __name__ == "__main__":
    main()
