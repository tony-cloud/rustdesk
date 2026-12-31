#!/usr/bin/env python3
"""Build the TcDesk browser controller in an isolated Flutter project."""

import argparse
import gzip
import hashlib
import json
import os
import shutil
import subprocess
import tempfile
from pathlib import Path

from generate import client_version
from libav_sources import stage_sources


HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
SDK_VERSION = "3.44.9"


def run(*args, directory, env=None):
    subprocess.run(args, cwd=directory, env=env, check=True)


def precompress_assets(web: Path) -> None:
    locales = web / "js/dist/locales"
    for path in web.rglob("*"):
        if "sources" in path.relative_to(web).parts:
            continue
        if path.suffix not in (".js", ".mjs", ".wasm", ".ttf", ".otf") and not (
            path.parent == locales and path.suffix == ".json"
        ):
            continue
        if not path.is_file() or path.stat().st_size < 1024:
            continue
        data = path.read_bytes()
        compressed = gzip.compress(data, compresslevel=9, mtime=0)
        if len(compressed) < len(data):
            path.with_name(path.name + ".gz").write_bytes(compressed)


def build(output, base_href, codec_source_archive):
    if output.exists():
        raise SystemExit(f"Output already exists: {output}. Choose a new output directory.")
    if not base_href.startswith("/") or not base_href.endswith("/") or base_href.startswith("//"):
        raise SystemExit("--base-href must be an absolute path with a trailing slash")

    flutter = shutil.which("flutter")
    if flutter is None:
        raise SystemExit(f"Put Flutter {SDK_VERSION} on PATH")
    env = os.environ.copy()
    version = json.loads(subprocess.check_output([flutter, "--version", "--machine"], text=True))
    if version["frameworkVersion"] != SDK_VERSION:
        raise SystemExit(f"Flutter {SDK_VERSION} required, found {version['frameworkVersion']}")
    run("python3", "codecs/build.py", "prepare", directory=HERE)
    if shutil.which("gsed"):
        with tempfile.TemporaryDirectory(prefix="tcdesk-web-gnu-") as commands:
            Path(commands, "sed").symlink_to(shutil.which("gsed"))
            env["PATH"] = commands + os.pathsep + env["PATH"]
            build_staged(flutter, output, base_href, codec_source_archive, env)
    else:
        build_staged(flutter, output, base_href, codec_source_archive, env)


def build_staged(flutter, output, base_href, codec_source_archive, env):
    with tempfile.TemporaryDirectory(prefix="tcdesk-web-build-") as temp:
        stage = Path(temp)
        project = stage / "flutter"
        web = project / "web"
        web.mkdir(parents=True)
        for folder in ("lib", "assets", "vendor"):
            src_folder = ROOT / "flutter" / folder
            if src_folder.exists():
                shutil.copytree(src_folder, project / folder)
        for name in ("pubspec.yaml", "pubspec.lock"):
            shutil.copy2(ROOT / "flutter" / name, project / name)
        for name in ("index.html", "startup.css", "flutter_bootstrap.js", "sw_cleanup.js", "manifest.json", "favicon.svg", "network.json"):
            shutil.copy2(ROOT / "flutter/web" / name, web / name)
        (web / "fonts").mkdir()
        shutil.copy2(ROOT / "flutter/web/fonts/sync_fonts.py", web / "fonts")
        shutil.copytree(ROOT / ".github/patches", stage / ".github/patches")

        run("npm", "ci", directory=HERE)
        run("npm", "run", "build", "--", str(web / "js/dist"), directory=HERE)
        if codec_source_archive:
            stage_sources(codec_source_archive, web / "js/dist/codecs/sources")
        env["PUB_CACHE"] = str(stage / "pub-cache")
        run("git", "init", "--quiet", directory=stage)
        run(
            "git", "add", "flutter/pubspec.yaml", "flutter/pubspec.lock",
            "flutter/lib/common.dart", "flutter/lib/common/widgets/dialog.dart",
            directory=stage,
        )
        run("bash", ".github/patches/apply_flutter_3.44_web_patches.sh", directory=stage, env=env)
        shutil.copy2(web / "fonts/RobotoMono-Regular.ttf", project / "assets")
        (web / "fonts/sync_fonts.py").unlink()
        run(
            flutter,
            "build", "web", "--release", "--no-pub", "--no-web-resources-cdn",
            "--pwa-strategy=none", "--base-href", base_href,
            directory=project, env=env,
        )
        # Replace Flutter's empty 0-byte service worker with a self-unregistering worker so
        # browsers upgrading from legacy RustDesk Web installs evict stale cached bundles.
        (project / "build/web/flutter_service_worker.js").write_text(
            "self.addEventListener('install', () => { self.skipWaiting(); });\n"
            "self.addEventListener('activate', (event) => {\n"
            "  event.waitUntil((async () => {\n"
            "    const keys = await caches.keys();\n"
            "    await Promise.all(keys.map((k) => caches.delete(k)));\n"
            "    await self.registration.unregister();\n"
            "    const clients = await self.clients.matchAll({ type: 'window' });\n"
            "    for (const client of clients) { client.navigate(client.url); }\n"
            "  })());\n"
            "});\n",
            encoding="utf-8",
        )
        # Stamp a content-based build version onto startup assets in index.html so
        # browsers bypass stale heuristic HTTP disk caches from prior deployments.
        digest = hashlib.sha256()
        for rel in ("main.dart.js", "js/dist/tcdesk.js", "startup.css", "sw_cleanup.js", "flutter_bootstrap.js", "favicon.svg"):
            p = project / "build/web" / rel
            if p.exists():
                digest.update(p.read_bytes())
        build_id = digest.hexdigest()[:12]
        # Settings gets the client version from the JS bridge, which uses Cargo.toml.
        version_file = project / "build/web/version.json"
        metadata = json.loads(version_file.read_text(encoding="utf-8"))
        metadata.update(version=client_version(), build_id=build_id)
        version_file.write_text(json.dumps(metadata), encoding="utf-8")
        index_html = project / "build/web/index.html"
        html = index_html.read_text(encoding="utf-8")
        for name in ("startup.css", "sw_cleanup.js", "flutter_bootstrap.js", "favicon.svg"):
            html = html.replace(f'"{name}"', f'"{name}?v={build_id}"')
        index_html.write_text(html, encoding="utf-8")
        precompress_assets(project / "build/web")
        shutil.copytree(project / "build/web", output)
    print(f"Built {output}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-href", default="/")
    parser.add_argument("--output", type=Path, default=ROOT / "flutter/build/tcdesk-web")
    parser.add_argument("--codec-source-archive", type=Path, help="Upstream libav.js release ZIP for a distributable build")
    args = parser.parse_args()
    build(args.output.resolve(), args.base_href, args.codec_source_archive)
