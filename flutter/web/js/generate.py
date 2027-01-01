#!/usr/bin/env python3
"""Generate the browser protocol, translations and build metadata from RustDesk sources."""

import base64
import hashlib
import json
import os
import re
import subprocess
import tomllib
from datetime import datetime, timezone
from pathlib import Path


HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
OUTPUT = HERE / "src/generated"
CHINESE_LOCALES = {"zh-cn": "cn", "zh-tw": "tw"}
STARTUP_KEYS = (
    "Control Remote Desktop", "Remote ID", "empty_recent_tip",
    "empty_favorite_tip", "empty_address_book_tip", "Login",
)
RUST_STRING = r'"(?:[^"\\]|\\[\s\S])*"'
PAIR = re.compile(rf"\(\s*({RUST_STRING})\s*,\s*({RUST_STRING})\s*,?\s*\),?")
ESCAPE = re.compile(r"\\(?:u\{[\da-fA-F_]+\}|x[\da-fA-F]{2}|\r?\n\s*|.)")


def rust_string(literal):
    def decode(match):
        escape = match[0][1:]
        if escape.startswith("u{"):
            return chr(int(escape[2:-1].replace("_", ""), 16))
        if escape.startswith("x"):
            return chr(int(escape[1:], 16))
        if escape.startswith(("\n", "\r\n")):
            return ""
        return {"n": "\n", "r": "\r", "t": "\t", "0": "\0", '\"': '\"', "'": "'", "\\": "\\"}[escape]

    return ESCAPE.sub(decode, literal[1:-1]).replace("\r\n", "\n")


def pairs(source):
    matches = list(PAIR.finditer(source))
    if len(matches) != len(re.findall(r'^\s*\(\s*"', source, re.MULTILINE)):
        raise ValueError("Rust translation list contains an unsupported string entry")
    return [(rust_string(pair[1]), rust_string(pair[2])) for pair in matches]


def startup_font(language, table):
    characters = sorted({ch for key in STARTUP_KEYS for ch in table[key] if not ch.isascii()})
    digest = hashlib.sha256("".join(characters).encode("utf-8")).hexdigest()[:16]
    return characters, HERE / "startup-fonts" / f"{language}.{digest}.woff2"


def generate_translations():
    source = (ROOT / "src/lang.rs").read_text(encoding="utf-8")
    language_list = re.search(r"pub const LANGS:.*?= &\[(.*?)\];", source, re.DOTALL)
    if language_list is None:
        raise ValueError("Cannot find LANGS in src/lang.rs")
    languages = pairs(language_list[1])
    file_names = {**CHINESE_LOCALES, "pt-br": "pt_BR", "pt-pt": "pt_PT"}
    locales = OUTPUT / "locales"
    locales.mkdir(exist_ok=True)
    locale_files = {}
    for language, _ in languages:
        path = ROOT / "src/lang" / f"{file_names.get(language, language)}.rs"
        table = dict(pairs(path.read_text(encoding="utf-8")))
        if language in CHINESE_LOCALES:
            _, font = startup_font(language, table)
            if not font.is_file():
                raise ValueError(f"Missing {font.name}. Regenerate with subset_startup_fonts.py")
            table["__startup_font"] = base64.b64encode(font.read_bytes()).decode("ascii")
        compact = json.dumps({k: v for k, v in table.items() if v}, ensure_ascii=False, separators=(",", ":"))
        if language == "en":
            english = compact
            continue
        data = compact.encode("utf-8")
        digest = hashlib.sha256(data).hexdigest()[:16]
        filename = f"{language}.{digest}.json"
        (locales / filename).write_bytes(data)
        locale_files[language] = filename

    for stale in locales.glob("*.json"):
        if stale.name not in locale_files.values():
            stale.unlink()

    (OUTPUT / "translations.ts").write_text(
        "export const languages: [string, string][] = " + json.dumps(languages) + ";\n"
        f"export const english: Record<string, string> = {english};\n"
        f"export const localeFiles: Record<string, string> = {json.dumps(locale_files)};\n",
        encoding="utf-8",
    )


def client_version():
    return tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))["package"]["version"]


def generate_metadata():
    version = client_version()
    config = (ROOT / "libs/hbb_common/src/config.rs").read_text(encoding="utf-8")

    def constant(name):
        match = re.search(rf"pub const {name}: &str = ({RUST_STRING});", config)
        if match is None:
            raise ValueError(f"Cannot find {name} in libs/hbb_common/src/config.rs")
        return rust_string(match[1])

    epoch = os.environ.get("SOURCE_DATE_EPOCH")
    build_date = datetime.fromtimestamp(int(epoch), timezone.utc).strftime("%Y-%m-%d %H:%M UTC") if epoch else ""
    (OUTPUT / "metadata.ts").write_text(
        f"export const version = {json.dumps(version)};\n"
        f"export const appName = {json.dumps(constant('DEFAULT_APP_NAME'))};\n"
        f"export const publicServerKey = {json.dumps(constant('PUBLIC_RS_PUB_KEY'))};\n"
        f"export const buildDate = {json.dumps(build_date)};\n",
        encoding="utf-8",
    )


def generate_protocol():
    plugin_suffix = ".cmd" if os.name == "nt" else ""
    plugin = HERE / "node_modules/.bin" / f"protoc-gen-ts_proto{plugin_suffix}"
    protocol_dirs = [ROOT / "libs/base/protos", ROOT / "libs/hbb_common/protos"]
    subprocess.run(
        [
            "protoc",
            f"--plugin=protoc-gen-ts_proto={plugin}",
            *(f"--proto_path={path}" for path in protocol_dirs),
            "--ts_proto_opt=esModuleInterop=true,snakeToCamel=false,oneof=unions-value,forceLong=bigint,env=browser",
            f"--ts_proto_out={OUTPUT}",
            "message.proto",
            "rendezvous.proto",
        ],
        check=True,
        cwd=HERE,
    )


if __name__ == "__main__":
    OUTPUT.mkdir(parents=True, exist_ok=True)
    generate_protocol()
    generate_translations()
    generate_metadata()
