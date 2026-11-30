#!/usr/bin/env python3
"""Bundle the font files and licenses used by the Flutter 3.44 web build."""

import hashlib
import io
import shutil
import urllib.request
import zipfile
from pathlib import Path


OUTPUT = Path(__file__).resolve().parent
FALLBACKS = "44bd38be0bc8c189a397ca6dd6f737746a9e0c6117b96a8f84f1edf6acd1206b"
FALLBACKS_SHA256 = "7dfb35718596d45cf31b442bc33e313fde4987a2037d6765405170782e0da83c"
ROBOTO = "5166f3d07889bf7d3732fb72e09623d7e52f862b"
ROBOTO_SHA256 = "35b02ca266b79eb4996590f15817425a1ce9ebf48f84471843233ff614656bf2"
ROBOTO_MONO = "7bf0b33178844cc7d0c9915b746ece1be7f46bea"


def download(url):
    with urllib.request.urlopen(url, timeout=120) as response:
        return response.read()


def install_fallbacks():
    url = f"https://chrome-infra-packages.appspot.com/dl/flutter/flutter_font_fallbacks/+/{FALLBACKS}"
    archive = download(url)
    if hashlib.sha256(archive).hexdigest() != FALLBACKS_SHA256:
        raise ValueError("Flutter font fallback archive does not match its pinned SHA-256")

    with zipfile.ZipFile(io.BytesIO(archive)) as fonts:
        for entry in fonts.infolist():
            if entry.is_dir() or entry.filename.startswith(".cipdpkg/"):
                continue
            path = OUTPUT / entry.filename
            if not path.resolve().is_relative_to(OUTPUT):
                raise ValueError(f"Unexpected font archive path: {entry.filename}")
            path.parent.mkdir(parents=True, exist_ok=True)
            with fonts.open(entry) as source, path.open("wb") as destination:
                shutil.copyfileobj(source, destination)


def install_terminal_font():
    base = f"https://raw.githubusercontent.com/googlefonts/RobotoMono/{ROBOTO_MONO}/"
    (OUTPUT / "RobotoMono-Regular.ttf").write_bytes(download(base + "fonts/ttf/RobotoMono-Regular.ttf"))
    (OUTPUT / "RobotoMono-OFL.txt").write_bytes(download(base + "OFL.txt"))


def install_base_font():
    path = "roboto/v32/KFOmCnqEu92Fr1Me4GZLCzYlKw.woff2"
    font = download(f"https://fonts.gstatic.com/s/{path}")
    if hashlib.sha256(font).hexdigest() != ROBOTO_SHA256:
        raise ValueError("Flutter Roboto font does not match its pinned SHA-256")
    destination = OUTPUT / path
    destination.parent.mkdir(parents=True, exist_ok=True)
    destination.write_bytes(font)
    license_url = f"https://raw.githubusercontent.com/googlefonts/roboto-3-classic/{ROBOTO}/OFL.txt"
    (OUTPUT / "Roboto-OFL.txt").write_bytes(download(license_url))


if __name__ == "__main__":
    install_fallbacks()
    install_base_font()
    install_terminal_font()
