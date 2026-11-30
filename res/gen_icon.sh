#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
python3 - <<'PY'
import re
import struct
import subprocess
import xml.etree.ElementTree as ET
from functools import lru_cache
from pathlib import Path

source = Path("res/scalable.svg").read_bytes()
root = ET.fromstring(source)
blue = root[0].attrib["fill"]
mark = root[1].attrib["d"]

def svg(body, viewbox="0 0 128 128"):
    return f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="{viewbox}">{body}</svg>\n'.encode()

def glyph(color):
    return f'<path fill="{color}" d="{mark}"/>'

@lru_cache(maxsize=None)
def png(art, size, background=None):
    args = ["rsvg-convert", "-w", str(size), "-h", str(size)]
    if background:
        args += ["-b", background]
    return subprocess.run(args, input=art, stdout=subprocess.PIPE, check=True).stdout

def ico(art, sizes):
    images = [png(art, size) for size in sizes]
    offset = 6 + 16 * len(sizes)
    entries = []
    for size, image in zip(sizes, images):
        pixel_size = size % 256
        entries.append(struct.pack("<BBBBHHII", pixel_size, pixel_size, 0, 0, 1, 32, len(image), offset))
        offset += len(image)
    return struct.pack("<HHH", 0, 1, len(images)) + b"".join(entries + images)

def icns(art):
    entries = []
    for kind, size in (
        (b"icp4", 16), (b"icp5", 32), (b"icp6", 64), (b"ic07", 128),
        (b"ic08", 256), (b"ic09", 512), (b"ic10", 1024),
        (b"ic11", 32), (b"ic12", 64), (b"ic13", 256), (b"ic14", 512),
    ):
        image = png(art, size)
        entries.append(kind + struct.pack(">I", len(image) + 8) + image)
    body = b"".join(entries)
    return b"icns" + struct.pack(">I", len(body) + 8) + body

for path in ("res/logo.svg", "flutter/assets/icon.svg"):
    Path(path).write_bytes(source)
logo_header = svg(
    f'<g transform="translate(8 0)">{source.decode().splitlines()[1].strip()}{glyph("#fff")}</g>'
    f'<text x="149" y="90" fill="{blue}" font-family="system-ui,sans-serif" '
    'font-weight="700" font-size="74" letter-spacing="-3">TcDesk</text>',
    "0 0 423 128",
)
Path("res/logo-header.svg").write_bytes(logo_header)

for filename, side in (
    ("32x32.png", 32), ("64x64.png", 64), ("128x128.png", 128),
    ("128x128@2x.png", 256), ("icon.png", 1024), ("mac-icon.png", 1024),
):
    Path("res", filename).write_bytes(png(source, side))
Path("res/mac-tray-dark-x2.png").write_bytes(png(svg(glyph("#000"), "15 18 98 98"), 44))
Path("res/mac-tray-light-x2.png").write_bytes(png(svg(glyph("#fff"), "15 18 98 98"), 44))
windows_icon = ico(source, (16, 24, 32, 48, 64, 128, 256))
Path("res/icon.ico").write_bytes(windows_icon)
Path("res/tray-icon.ico").write_bytes(ico(source, (32,)))
Path("flutter/windows/runner/resources/app_icon.ico").write_bytes(windows_icon)
Path("flutter/macos/Runner/AppIcon.icns").write_bytes(icns(source))

android = Path("flutter/android/app/src/main/res")
foreground = svg(glyph("#fff"), "-27 -27 182 182")
stat = svg(glyph("#fff"), "18 18 92 92")
circle = svg(f'<circle cx="64" cy="64" r="61" fill="{blue}"/>{glyph("#fff")}')
for density, side in (("mdpi", 48), ("hdpi", 72), ("xhdpi", 96), ("xxhdpi", 144), ("xxxhdpi", 192)):
    folder = android / f"mipmap-{density}"
    (folder / "ic_launcher.png").write_bytes(png(source, side))
    (folder / "ic_launcher_round.png").write_bytes(png(circle, side))
    (folder / "ic_launcher_foreground.png").write_bytes(png(foreground, side * 9 // 4))
    (folder / "ic_stat_logo.png").write_bytes(png(stat, side // 2))

ios = Path("flutter/ios/Runner/Assets.xcassets")
ios_icon = svg(glyph("#fff"))
for path in (ios / "AppIcon.appiconset").glob("Icon-App-*.png"):
    size, scale = re.fullmatch(r"Icon-App-([\d.]+)x[\d.]+@(\d)x\.png", path.name).groups()
    path.write_bytes(png(ios_icon, int(float(size) * int(scale)), blue))
for scale in (1, 2, 3):
    suffix = "" if scale == 1 else f"@{scale}x"
    (ios / "LaunchImage.imageset" / f"LaunchImage{suffix}.png").write_bytes(png(source, 112 * scale))
PY
