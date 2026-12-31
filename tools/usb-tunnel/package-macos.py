"""Prepare an unsigned, fresh-install macOS product for a trusted TcDesk USB build."""

import argparse
import os
from pathlib import Path
import plistlib
import re
import shutil
import stat
import subprocess
import tempfile
import xml.etree.ElementTree as ET


REPO = Path(__file__).resolve().parents[2]
APP = "TcDesk.app"
BUNDLE_ID = "org.tonycloud.tcdesk"
GUI = Path("Contents/MacOS/TcDesk")
SERVICE = Path("Contents/MacOS/service")
LIBRARY = Path("Contents/Frameworks/liblibrustdesk.dylib")
SOCKET = b"/private/var/db/tcdesk/usb/tcdesk-usb-v1.sock"
DOMAINS = {"enable_anywhere": "false", "enable_currentUserHome": "false",
           "enable_localSystem": "true"}
DEVELOPER_ID = (
    'anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists '
    'and certificate leaf[field.1.2.840.113635.100.6.1.13] exists '
    'and certificate leaf[subject.OU] = "43FN6K7B4C"'
)
PREINSTALL = """#!/bin/sh
set -eu
if [ "$3" != / ] || [ ! -d /Applications ] || [ -L /Applications ]; then
    echo "TcDesk requires /Applications on the startup volume." >&2
    exit 1
fi
for path in /Applications/TcDesk.app \\
    /Library/LaunchDaemons/org.tonycloud.TcDesk_service.plist \\
    /Library/LaunchAgents/org.tonycloud.TcDesk_server.plist
do
    if [ -e "$path" ] || [ -L "$path" ]; then
        echo "Fresh installation requires an absent $path." >&2
        exit 1
    fi
done
"""


def require(condition, message):
    if not condition:
        raise ValueError(message)


def run(*args):
    return subprocess.check_output(args, text=True)


def check_tree(app):
    require(app.name == APP and stat.S_ISDIR(app.lstat().st_mode), f"Expected a real {APP}")
    for path in app.rglob("*"):
        mode = path.lstat().st_mode
        if stat.S_ISLNK(mode):
            target = Path(os.readlink(path))
            frameworks = app / "Contents/Frameworks"
            parent = next((p for p in path.parents if p.suffix == ".framework"), None)
            require(parent and frameworks in parent.parents and not target.is_absolute()
                    and ".." not in target.parts and parent.resolve() in path.resolve(strict=True).parents,
                    f"Unsafe framework link: {path}")
        else:
            require(stat.S_ISDIR(mode) or stat.S_ISREG(mode), f"Special file: {path}")
    for path in (GUI, SERVICE, LIBRARY, Path("Contents/Info.plist")):
        require(stat.S_ISREG((app / path).lstat().st_mode), f"Expected a regular file: {path}")


def metadata(app):
    info = plistlib.loads((app / "Contents/Info.plist").read_bytes())
    require(info.get("CFBundleIdentifier") == BUNDLE_ID and info.get("CFBundleExecutable") == GUI.name,
            "Unexpected bundle identifier or executable")
    minimum = info.get("LSMinimumSystemVersion", "")
    require(re.fullmatch(r"[0-9]+(?:\.[0-9]+){0,2}", minimum) and int(minimum.split(".")[0]) >= 13,
            "Expected a minimum macOS version of 13 or later")
    archs = set(run("lipo", "-archs", app / GUI).split())
    require(archs and archs <= {"arm64", "x86_64"}, f"Unsupported architectures: {archs}")
    for binary in (SERVICE, LIBRARY):
        require(set(run("lipo", "-archs", app / binary).split()) == archs,
                f"Architecture mismatch: {binary}")
        if len(archs) == 1:
            require(SOCKET in (app / binary).read_bytes(), f"Missing USB socket marker: {binary}")
            continue
        with tempfile.TemporaryDirectory() as tmp:
            for arch in archs:
                part = Path(tmp) / arch
                run("lipo", app / binary, "-thin", arch, "-output", part)
                require(SOCKET in part.read_bytes(), f"Missing USB socket marker: {binary} ({arch})")
    return info["CFBundleShortVersionString"], {"os": [minimum], "arch": sorted(archs)}


def verify(app, inspect):
    options = [] if inspect else ["-R", "=" + DEVELOPER_ID]
    for code in (app, app / SERVICE, app / LIBRARY):
        run("codesign", "--verify", "--deep", "--strict", "--all-architectures", *options, code)


def components(bundles):
    for bundle in bundles:
        yield bundle
        yield from components(bundle.get("ChildBundles", []))


def build_product(work, stage, version, requirements):
    scripts = work / "scripts"
    scripts.mkdir()
    guard = scripts / "preinstall"
    guard.write_text(PREINSTALL)
    guard.chmod(0o755)

    plist = work / "components.plist"
    run("pkgbuild", "--analyze", "--root", stage, plist)
    bundles = plistlib.loads(plist.read_bytes())
    for bundle in components(bundles):
        bundle["BundleIsRelocatable"] = False
    outer = next((b for b in bundles if Path(b["RootRelativeBundlePath"]) == Path(APP)), None)
    require(outer, f"pkgbuild did not find {APP}")
    outer["BundleOverwriteAction"] = "upgrade"
    plist.write_bytes(plistlib.dumps(bundles))
    component = work / "TcDesk.pkg"
    run("pkgbuild", "--root", stage, "--install-location", "/Applications",
        "--ownership", "recommended", "--identifier", BUNDLE_ID + ".usb",
        "--version", version, "--component-plist", plist, "--scripts", scripts, component)

    product = work / "product.plist"
    product.write_bytes(plistlib.dumps(requirements))
    dist = work / "Distribution"
    run("productbuild", "--synthesize", "--product", product, "--package", component, dist)
    xml = ET.parse(dist)
    domains = xml.find("domains")
    if domains is None:
        domains = ET.SubElement(xml.getroot(), "domains")
    domains.attrib = DOMAINS
    xml.write(dist, encoding="utf-8", xml_declaration=True)
    package = work / "TcDesk-unsigned.pkg"
    run("productbuild", "--distribution", dist, "--package-path", work, package)
    return package


def inspect_product(package, inspect, requirements):
    expanded = package.parent / "expanded"
    run("pkgutil", "--expand-full", package, expanded)
    component = expanded / "TcDesk.pkg"
    require(set(expanded.iterdir()) == {component, expanded / "Distribution"},
            "Unexpected product contents")
    dist = ET.parse(expanded / "Distribution")
    versions = dist.findall("volume-check/allowed-os-versions/os-version")
    options = dist.find("options")
    domains = dist.find("domains")
    require(domains is not None and domains.attrib == DOMAINS and options is not None
            and sorted(options.get("hostArchitectures", "").split(",")) == requirements["arch"]
            and [v.get("min") for v in versions] == requirements["os"],
            "Unexpected installer domains, architectures or macOS requirement")
    info = ET.parse(component / "PackageInfo").getroot()
    require(info.get("install-location") == "/Applications" and info.get("auth") == "root"
            and info.get("relocatable") == "false" and info.find("relocate/*") is None,
            "Unexpected installation location, authorization or relocation")
    guard = component / "Scripts/preinstall"
    require(info.find("scripts/preinstall[@file='./preinstall']") is not None
            and list(guard.parent.iterdir()) == [guard] and guard.read_bytes() == PREINSTALL.encode()
            and guard.stat().st_mode & 0o111, "Unexpected installer scripts")
    payload = component / "Payload"
    app = payload / APP
    require(list(payload.iterdir()) == [app], "Expected only TcDesk.app in the payload")
    check_tree(app)
    expected = {Path("."), Path(APP)} | {p.relative_to(payload) for p in app.rglob("*")}
    entries = set()
    for line in run("lsbom", "-p", "fmug", component / "Bom").splitlines():
        name, mode, uid, gid = line.split("\t")
        path = Path(name)
        mode = int(mode, 8)
        require(uid == gid == "0" and (stat.S_ISLNK(mode) or not mode & 0o6022),
                f"Unsafe package ownership or mode: {path}")
        # pkgutil restores AppleDouble metadata as attributes on the matching payload entry.
        if path.name.startswith("._") and path not in expected:
            require(path.with_name(path.name[2:]) in expected, f"Unpaired metadata: {path}")
            continue
        entries.add(path)
        if path in (Path(APP), Path(APP) / "Contents", Path(APP) / GUI.parent,
                    Path(APP) / GUI, Path(APP) / SERVICE):
            require(stat.S_IMODE(mode) == 0o755, f"Expected 0755: {path}")
    require(entries == expected, f"Unexpected payload entries: {entries ^ expected}")
    require(metadata(app)[1] == requirements, "Unexpected payload requirements")
    verify(app, inspect)


def package_app(source, output):
    check_tree(source)
    inspect = output is None
    if not inspect:
        require(output.suffix == ".pkg" and not os.path.lexists(output)
                and not any(parent.samefile(source) or parent.samefile("/Applications")
                            for parent in output.resolve().parents),
                "Choose a new .pkg file outside the input app and /Applications")
        verify(source, False)
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        stage = work / "root"
        stage.mkdir()
        app = stage / APP
        run("ditto", "--noacl", source.absolute(), app)
        check_tree(app)
        version, requirements = metadata(app)
        run("chmod", "-RN", stage)
        run("chmod", "-R", "go-w,ug-s", stage)
        for path in (stage, app, app / "Contents", app / GUI.parent, app / GUI, app / SERVICE):
            path.chmod(0o755)
        if inspect:
            run("bash", REPO / ".github/scripts/sign-macos-app.sh", app, "-",
                REPO / "flutter/macos/Runner/Release.entitlements")
        verify(app, inspect)
        package = build_product(work, stage, version, requirements)
        inspect_product(package, inspect, requirements)
        if output:
            with package.open("rb") as src, output.open("xb") as dst:
                shutil.copyfileobj(src, dst)
            print(f"Prepared unsigned product: {output}")
        else:
            print("Inspection passed. The temporary ad hoc product will be deleted.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("app", type=Path)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--inspect-only", action="store_true", help="Ad hoc sign a disposable copy")
    mode.add_argument("--output", type=Path, help="New unsigned product .pkg for release signing")
    args = parser.parse_args()
    try:
        package_app(args.app, args.output)
    except (OSError, ValueError, KeyError, RuntimeError, ET.ParseError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"Packaging failed: {error}\n")
