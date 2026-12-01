#!/usr/bin/env python3
"""Build, verify and package the TcDesk video decoder."""

import argparse
import bz2
import fcntl
import hashlib
import json
import lzma
import os
import re
import shutil
import subprocess
import tempfile
import urllib.request
import zipfile
from pathlib import Path


RECIPE = Path(__file__).resolve()
LOCK = RECIPE.with_name("inputs.lock.json")
WRAPPER_PATCH = RECIPE.with_name("libav-on-worker.patch")
RECIPE_FILES = (RECIPE, LOCK, WRAPPER_PATCH)
VARIANT = "tcdesk-video"
RELEASE = "tcdesk-video-r1"
ASSET = "libav-6.11.9.0.2-tcdesk-video"
SUFFIXES = (".mjs", ".js", ".wasm.mjs", ".wasm.js", ".wasm.wasm")
FRAGMENTS = [
    "avcodec", "swscale", "parser-av1", "decoder-libdav1d",
    "parser-h264", "decoder-h264", "parser-hevc", "decoder-hevc",
]
PRESET_FLAGS = ["--disable-autodetect", "--disable-gpl", "--disable-nonfree", "--disable-version3"]
HEAP_LIMIT = 384 * 1024 * 1024
INFO = "build.json"


def sha256(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def load_lock():
    lock = json.loads(LOCK.read_text(encoding="utf-8"))
    if not WRAPPER_PATCH.is_file() or sha256(WRAPPER_PATCH) != lock["wrapperPatchSha256"]:
        raise SystemExit(f"Missing or SHA-256 mismatch for codec input {WRAPPER_PATCH.name}")
    return lock


def write_json(path, data):
    path.write_text(json.dumps(data, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def run(*command, cwd=None, **kwargs):
    return subprocess.run(command, cwd=cwd, check=True, **kwargs)


def input_files(lock):
    return lock["archives"] | {npm_filename(item): item for item in lock["npm"].values()}


def npm_filename(item):
    return item["url"].rsplit("/", 1)[1]


def check_input(inputs, filename, entry):
    path = inputs / filename
    return path.is_file() and sha256(path) == entry["sha256"]


def stage_inputs(inputs, lock, offline):
    inputs.mkdir(parents=True, exist_ok=True)
    for filename, entry in input_files(lock).items():
        if check_input(inputs, filename, entry):
            continue
        if offline:
            raise SystemExit(f"Missing or SHA-256 mismatch for codec input {filename} in {inputs}")
        print(f"Fetching codec input {filename}", flush=True)
        with tempfile.TemporaryDirectory(dir=inputs, prefix="download-") as temp:
            target = Path(temp) / filename
            try:
                with urllib.request.urlopen(entry["url"], timeout=90) as response, target.open("wb") as out:
                    shutil.copyfileobj(response, out)
            except OSError as error:
                raise SystemExit(f"Cannot fetch codec input {filename}: {error}") from error
            if not check_input(Path(temp), filename, entry):
                raise SystemExit(f"SHA-256 mismatch for codec input {filename}")
            target.replace(inputs / filename)


def extract(archive, destination):
    destination.mkdir(parents=True, exist_ok=True)
    run("tar", "-xf", archive, "--strip-components=1", "-C", destination)


def stage_build_tools(work, inputs, lock, libav, jobs):
    tools = work / "tools"
    bin_dir = tools / "bin"
    bin_dir.mkdir(parents=True)
    pkgconf = work / "pkgconf"
    extract(inputs / lock["tools"]["pkgconf"], pkgconf)
    run("./configure", f"--prefix={tools}", "--disable-shared", cwd=pkgconf)
    run("make", f"-j{jobs}", "install", cwd=pkgconf)
    (bin_dir / "pkg-config").symlink_to("pkgconf")
    with zipfile.ZipFile(inputs / lock["tools"]["ninja"]) as ninja:
        (bin_dir / "ninja").write_bytes(ninja.read("ninja"))
    (bin_dir / "ninja").chmod(0o755)
    with zipfile.ZipFile(inputs / lock["tools"]["meson"]) as meson:
        meson.extractall(tools / "python")
    (bin_dir / "meson").write_text('#!/bin/sh\nexec python3 -m mesonbuild.mesonmain "$@"\n', encoding="utf-8")
    (bin_dir / "meson").chmod(0o755)
    os.environ["PATH"] = f"{bin_dir}:{os.environ['PATH']}"
    os.environ["PYTHONPATH"] = str(tools / "python")

    upstream = json.loads((libav / "package-lock.json").read_text(encoding="utf-8"))["packages"]
    if {path: item["resolved"] for path, item in upstream.items() if path} != {
        path: item["url"] for path, item in lock["npm"].items()
    }:
        raise SystemExit("The pinned libav.js npm package list does not match its upstream lock")
    for path, item in lock["npm"].items():
        extract(inputs / npm_filename(item), libav / path)
    bin_dir = libav / "node_modules/.bin"
    bin_dir.mkdir()
    (bin_dir / "terser").symlink_to("../terser/bin/terser")


def validate_configuration(ffmpeg):
    components = (ffmpeg / "config_components.h").read_text(encoding="utf-8")
    config = (ffmpeg / "config.h").read_text(encoding="utf-8")
    decoders = set(re.findall(r"^#define CONFIG_(\w+)_DECODER 1$", components, re.MULTILINE))
    if decoders != {"H264", "HEVC", "LIBDAV1D"}:
        raise SystemExit(f"Unexpected FFmpeg decoders: {sorted(decoders)}")
    if re.search(r"^#define CONFIG_\w+_(ENCODER|DEMUXER|MUXER) 1$", components, re.MULTILINE):
        raise SystemExit("FFmpeg enabled an encoder or file format")
    for macro in ("GPL", "NONFREE", "VERSION3"):
        if f"#define CONFIG_{macro} 0\n" not in config:
            raise SystemExit(f"FFmpeg did not disable CONFIG_{macro}")
    if '#define FFMPEG_LICENSE "LGPL version 2.1 or later"\n' not in config:
        raise SystemExit("The FFmpeg configuration must report LGPL 2.1 or later")


def write_sources(output, inputs, lock, libav, ffmpeg, generated):
    sources = output / "sources"
    (sources / "inputs").mkdir(parents=True)
    for filename in input_files(lock):
        shutil.copyfile(inputs / filename, sources / "inputs" / filename)
    for file in RECIPE_FILES:
        shutil.copyfile(file, sources / file.name)
    (sources / "configure").mkdir()
    for filename in ("config.json", "ffmpeg-config.txt", "link-flags.txt", "libs.txt", "deps.mk"):
        shutil.copyfile(generated / filename, sources / "configure" / filename)
    for filename in ("config.h", "config_components.h"):
        shutil.copyfile(ffmpeg / filename, sources / "configure" / filename)
    (sources / "README.txt").write_text(
        f"Corresponding sources for {RELEASE}\n\n"
        "The input archives contain the upstream sources, wrapper patches and build-time dependencies.\n"
        "The recipe regenerates the static FFmpeg, dav1d and emfiberthreads linker inputs before relinking.\n"
        "Run the recipe from this directory with Python 3.11+ and Docker.\n\n"
        f"  docker pull --platform {lock['platform']} {lock['image']}\n"
        "  TCDESK_CODEC_CACHE=/tmp/tcdesk-relink python3 build.py prepare --offline --inputs inputs\n\n"
        "Use a fresh cache directory for a clean rebuild. The compile container has no network.\n"
        "The package command copies the rebuilt variant into a deployment's js/dist/codecs directory.\n"
        "Keep its JavaScript loader, worker scripts and Wasm together when replacing the module.\n",
        encoding="utf-8",
    )
    notices = []
    emscripten = Path("/emsdk/upstream/emscripten")
    emfiberthreads = libav / "build/emfiberthreads/emfiberthreads-1.3"
    for name, path in (
        ("libav.js", libav / lock["licenses"]["libav.js"]),
        ("FFmpeg 9.0.2", ffmpeg.parent / "COPYING.LGPLv2.1"),
        ("dav1d 1.5.4 (BSD-2-Clause)", libav / "build/dav1d-1.5.4/COPYING"),
        ("emfiberthreads 1.3", emfiberthreads / lock["licenses"]["emfiberthreads"]),
        ("Emscripten 6.0.5", emscripten / "LICENSE"),
        ("Emscripten's musl libc", emscripten / "system/lib/libc/musl/COPYRIGHT"),
        ("Ninja 1.13.1", inputs / "ninja-1.13.1-COPYING"),
    ):
        notices.append(f"{name}\n\n{path.read_text(encoding='utf-8').strip()}")
    (output / "LICENSES.txt").write_text("\n\n".join(notices) + "\n", encoding="utf-8")


def compile_variant(jobs):
    work = Path("/work")
    inputs = Path("/inputs")
    lock = load_lock()
    version = run("emcc", "--version", capture_output=True, text=True).stdout.splitlines()[0]
    if not re.search(r"\b6\.0\.5\b", version):
        raise SystemExit(f"Expected Emscripten 6.0.5, found {version}")
    stage_inputs(inputs, lock, offline=True)
    libav = work / "libav"
    extract(inputs / "libav.js.tar.gz", libav)
    run("patch", "-p1", "-i", WRAPPER_PATCH, cwd=libav)
    stage_build_tools(work, inputs, lock, libav, jobs)

    src = libav / "build"
    src.mkdir(exist_ok=True)
    for name in ("ffmpeg-9.0.2.tar.xz", "emfiberthreads-1.3.tar.gz"):
        shutil.copyfile(inputs / name, src / name)
    # The upstream Makefile expects a bzip2-compressed copy of the same dav1d tar stream.
    with lzma.open(inputs / "dav1d-1.5.4.tar.xz") as archive, bz2.open(src / "dav1d-1.5.4.tar.bz2", "wb") as dest:
        shutil.copyfileobj(archive, dest)

    run("node", "mkconfig.js", VARIANT, json.dumps(FRAGMENTS), cwd=libav / "configs")
    generated = libav / "configs/configs" / VARIANT
    with (generated / "ffmpeg-config.txt").open("a", encoding="utf-8") as flags:
        flags.write("\n".join(PRESET_FLAGS) + "\n")
    heap_flags = work / "heap.mk"
    heap_flags.write_text(f"EFLAGS += -s MAXIMUM_MEMORY={HEAP_LIMIT}\n", encoding="utf-8")
    make = ("make", "-f", "Makefile", "-f", heap_flags, f"-j{jobs}")
    # Upstream uses PWD, which subprocess's cwd argument does not update.
    make_env = os.environ | {"PWD": str(libav)}
    run(*make, f"dist/{ASSET}.mjs", f"dist/{ASSET}.js", f"dist/{ASSET}.wasm.mjs", cwd=libav, env=make_env)
    wasm = libav / "dist" / f"{ASSET}.wasm.wasm"
    module_wasm = sha256(wasm)
    run(*make, f"dist/{ASSET}.wasm.js", cwd=libav, env=make_env)
    if sha256(wasm) != module_wasm:
        raise SystemExit("The libav.js classic and module workers generated different Wasm")

    ffmpeg = libav / "build/ffmpeg-9.0.2" / f"build-base-{VARIANT}"
    validate_configuration(ffmpeg)
    output = work / RELEASE
    output.mkdir()
    for suffix in SUFFIXES:
        filename = ASSET + suffix
        shutil.copyfile(libav / "dist" / filename, output / filename)
    write_sources(output, inputs, lock, libav, ffmpeg, generated)
    files = {str(path.relative_to(output)): sha256(path) for path in sorted(output.rglob("*")) if path.is_file()}
    write_json(output / INFO, {
        "revision": RELEASE, "image": lock["image"], "platform": lock["platform"],
        "emscripten": version, "libavCommit": lock["libavCommit"], "fragments": FRAGMENTS,
        "maximumMemoryBytes": HEAP_LIMIT, "files": files,
    })


def verified(output, lock):
    try:
        manifest = json.loads((output / INFO).read_text(encoding="utf-8"))
        if (manifest["revision"], manifest["image"], manifest["platform"], manifest["libavCommit"]) != (
            RELEASE, lock["image"], lock["platform"], lock["libavCommit"]
        ):
            return False
        files = manifest["files"]
        recipe_files = {f"sources/{file.name}": sha256(file) for file in RECIPE_FILES}
        required = {ASSET + suffix for suffix in SUFFIXES} | {"LICENSES.txt", "sources/README.txt"} | recipe_files.keys()
        if not required <= files.keys():
            return False
        if any(files[name] != digest for name, digest in recipe_files.items()):
            return False
        if any(files.get(f"sources/inputs/{name}") != entry["sha256"] for name, entry in input_files(lock).items()):
            return False
        actual = {
            str(path.relative_to(output)): sha256(path)
            for path in output.rglob("*") if path.is_file() and path != output / INFO
        }
        return files == actual
    except (OSError, ValueError, KeyError, TypeError):
        return False


def prepare(inputs=None, offline=False):
    lock = load_lock()
    default_cache = Path.home() / ".cache/tcdesk-web-codecs"
    cache = Path(os.environ.get("TCDESK_CODEC_CACHE", default_cache)).resolve()
    key = hashlib.sha256(b"".join(file.read_bytes() for file in RECIPE_FILES)).hexdigest()
    stage = cache / key
    stage.mkdir(parents=True, exist_ok=True)
    output = stage / RELEASE
    with (stage / "lock").open("a") as mutex:
        fcntl.flock(mutex, fcntl.LOCK_EX)
        if verified(output, lock):
            return output
        inputs = inputs.resolve() if inputs else stage / "inputs"
        stage_inputs(inputs, lock, offline)
        if not shutil.which("docker"):
            raise SystemExit(f"Docker is required to build {RELEASE} in {lock['image']}")
        image = lock["image"]
        available = subprocess.run(("docker", "image", "inspect", image), capture_output=True)
        if available.returncode:
            if offline:
                raise SystemExit(f"Missing local codec toolchain image {image}")
            run("docker", "pull", "--platform", lock["platform"], image)
        jobs = int(os.environ.get("TCDESK_CODEC_JOBS", min(os.cpu_count() or 2, 4)))
        if jobs < 1:
            raise SystemExit("TCDESK_CODEC_JOBS must be at least 1")
        with tempfile.TemporaryDirectory(dir=stage, prefix="compile-") as temp:
            run(
                "docker", "run", "--rm", "--pull=never", "--network=none", "--platform", lock["platform"],
                "--user", f"{os.getuid()}:{os.getgid()}", "--workdir", "/work",
                "-e", "LC_ALL=C", "-e", "TZ=UTC", "-e", "SOURCE_DATE_EPOCH=1",
                "-v", f"{temp}:/work", "-v", f"{inputs}:/inputs:ro",
                *(argument for file in RECIPE_FILES for argument in ("-v", f"{file}:/recipe/{file.name}:ro")),
                image, "python3", f"/recipe/{RECIPE.name}", "compile", str(jobs),
            )
            artifact = Path(temp) / RELEASE
            if not verified(artifact, lock):
                raise SystemExit(f"Invalid {RELEASE} build outputs")
            if output.exists():
                shutil.rmtree(output)
            artifact.rename(output)
    return output


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    prep = commands.add_parser("prepare")
    prep.add_argument("--inputs", type=Path)
    prep.add_argument("--offline", action="store_true")
    package = commands.add_parser("package")
    package.add_argument("destination", type=Path)
    compile_ = commands.add_parser("compile", help=argparse.SUPPRESS)
    compile_.add_argument("jobs", type=int)
    args = parser.parse_args()
    if args.command == "compile":
        compile_variant(args.jobs)
    elif args.command == "prepare":
        print(prepare(args.inputs, args.offline))
    else:
        shutil.copytree(prepare(), args.destination / RELEASE, dirs_exist_ok=True)


if __name__ == "__main__":
    main()
