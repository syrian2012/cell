#!/usr/bin/env python3
"""Generate the "big page" benchmark content: big.html (~220 KB) plus 50 PNG images (~27 MB).

Usage: gen-bigpage.py [OUTPUT_DIR]   (default: bench/app/public)

Images are noisy gradients written without external libraries, so they are realistic in size and barely
compressible. The output is deterministic (fixed seed) and is not committed to git.
It also writes images.txt (the image paths), used to build a "page load" request mix for wrk/wrk2.
"""
import os
import random
import struct
import sys
import zlib

out = sys.argv[1] if len(sys.argv) > 1 else os.path.join(os.path.dirname(__file__), "..", "app", "public")
os.makedirs(out, exist_ok=True)
os.chdir(out)
random.seed(42)
os.makedirs("img", exist_ok=True)


def png(path, w, h):
    rows = bytearray()
    for y in range(h):
        rows.append(0)
        for x in range(w):
            n = random.getrandbits(6)
            rows += bytes(((x * 255 // w + n) & 255, (y * 255 // h + n) & 255, ((x + y) * 127 // (w + h) + n) & 255))

    def chunk(t, d):
        c = struct.pack(">I", len(d)) + t + d
        return c + struct.pack(">I", zlib.crc32(t + d) & 0xFFFFFFFF)

    data = (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(bytes(rows), 6)) + chunk(b"IEND", b""))
    with open(path, "wb") as f:
        f.write(data)


images = ([(f"img/thumb-{i:02d}.png", 160, 120) for i in range(30)]
          + [(f"img/photo-{i:02d}.png", 640, 480) for i in range(15)]
          + [(f"img/hero-{i:02d}.png", 1280, 720) for i in range(5)])
for p, w, h in images:
    png(p, w, h)

words = ("cell docker namespace overlay ipvlan cgroup runtime nginx node kernel network image layer "
         "process memory latency throughput benchmark container host").split()


def para():
    return " ".join(random.choice(words) for _ in range(random.randint(40, 90))).capitalize() + "."


html = ["<!doctype html><html><head><meta charset='utf-8'><title>Cell big page</title>",
        "<style>body{font-family:sans-serif;max-width:1100px;margin:auto}img{margin:4px}"
        ".hero{width:100%}.gallery img{width:160px}.photos img{width:320px}</style></head><body>",
        "<h1>Big page test</h1>"]
for i in range(5):
    html.append(f"<img class='hero' src='img/hero-{i:02d}.png' alt='hero {i}' width='1280' height='720'>")
    html += [f"<p>{para()}</p>" for _ in range(40)]
html.append("<div class='photos'>" + "".join(
    f"<img src='img/photo-{i:02d}.png' width='640' height='480' alt='photo {i}'>" for i in range(15)) + "</div>")
html.append("<div class='gallery'>" + "".join(
    f"<img src='img/thumb-{i:02d}.png' width='160' height='120' alt='thumb {i}'>" for i in range(30)) + "</div>")
html.append("<table border='1'>" + "".join(
    "<tr>" + "".join(f"<td>{random.randint(0, 99999)}</td>" for _ in range(10)) + "</tr>" for _ in range(800)) + "</table>")
html.append("</body></html>")
with open("big.html", "w") as f:
    f.write("\n".join(html))
with open("images.txt", "w") as f:
    f.write("\n".join(p for p, _, _ in images) + "\n")
print(f"wrote big.html and {len(images)} images to {os.getcwd()}")
