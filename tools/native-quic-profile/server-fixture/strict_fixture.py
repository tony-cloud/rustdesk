#!/usr/bin/env python3
"""Prepare or start the pinned, loopback-only Transport V1 server fixture."""

import argparse
import os
from pathlib import Path
import stat
import subprocess
import sys


SERVER_REV = "425b1920368813fb63092d592584fbccb961626f"
HBB_REV = "c8682e8ea914533cc72c556a91cc2ecc58e3c3ec"
HBB = Path("libs/hbb_common")
FILES = Path(__file__).resolve().parent


def git_environment():
    local_vars = subprocess.check_output(["git", "rev-parse", "--local-env-vars"])
    excluded = set(local_vars.decode().split())
    return {key: value for key, value in os.environ.items() if key not in excluded}


def git(source, *args, **options):
    return subprocess.run(
        ["git", "--no-replace-objects", "-C", source, *args],
        check=True,
        env=git_environment(),
        **options,
    ).stdout


def archive(source, revision, destination, *paths):
    data = git(source, "archive", "--format=tar", revision, *paths, stdout=subprocess.PIPE)
    subprocess.run(["tar", "-xf", "-", "-C", destination], input=data, check=True)


def prepare(source, destination):
    source = source.resolve(strict=True)
    hbb_source = source / HBB
    checkout = git(hbb_source, "rev-parse", "--show-toplevel", stdout=subprocess.PIPE)
    if Path(os.fsdecode(checkout.strip())).resolve(strict=True) != hbb_source:
        raise ValueError(f"expected an initialized submodule at {hbb_source}")
    gitlink = git(source, "ls-tree", SERVER_REV, str(HBB), stdout=subprocess.PIPE).split()
    if gitlink != [b"160000", b"commit", HBB_REV.encode(), os.fsencode(HBB)]:
        raise ValueError("unexpected server hbb_common gitlink")

    destination = destination.absolute()
    if destination.resolve().is_relative_to(source):
        raise ValueError("the build overlay must be outside the server checkout")
    destination.mkdir(mode=0o700)
    archive(
        source, SERVER_REV, destination,
        ".cargo/config.toml", "Cargo.lock", "Cargo.toml", "build.rs", "crates",
        "db_v2.sqlite3", "src", "web/console/public/tcdesk.png", "web/rapidoc/index.html",
    )
    (destination / HBB).mkdir(parents=True)
    archive(hbb_source, HBB_REV, destination / HBB)

    patch = (FILES / "server.patch").read_bytes()
    git(destination, "apply", "--check", "-", input=patch)
    git(destination, "apply", "-", input=patch)
    example = destination / "examples" / "native_v1_strict_fixture.rs"
    example.parent.mkdir()
    example.write_bytes((FILES / "native_v1_strict_fixture.rs").read_bytes())
    events = destination / "src" / "strict_fixture_events.rs"
    events.write_bytes((FILES / "strict_fixture_events.rs").read_bytes())
    print(destination)


def run(binary, root, udp_proxy=False):
    if root is None:
        raise ValueError("specify --root or set NATIVE_V1_FIXTURE_ROOT")
    if root.is_symlink() or not root.is_dir():
        raise ValueError("the fixture root must be a private directory")
    root = root.resolve(strict=True)
    if stat.S_IMODE(root.stat().st_mode) != 0o700:
        raise ValueError("the fixture root must have mode 0700")
    binary = binary.resolve(strict=True)
    os.chdir(root)
    os.umask(0o077)
    env = {"NATIVE_V1_FIXTURE_ROOT": str(root)}
    if udp_proxy or os.environ.get("NATIVE_V1_UDP_PROXY") == "1":
        env["NATIVE_V1_UDP_PROXY"] = "1"
    os.execve(binary, [str(binary)], env)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    prep = commands.add_parser("prepare", help="create a source-only fixture overlay")
    prep.add_argument("--server-source", type=Path, required=True)
    prep.add_argument("--destination", type=Path, required=True)
    launch = commands.add_parser("run", help="run the compiled fixture in the foreground")
    launch.add_argument("--binary", type=Path, required=True)
    launch.add_argument("--root", type=Path, default=os.environ.get("NATIVE_V1_FIXTURE_ROOT"))
    launch.add_argument("--udp-proxy", action="store_true",
                        help="place a bounded loopback UDP impairment forwarder ahead of HBBr")
    args = parser.parse_args()
    try:
        if args.command == "prepare":
            prepare(args.server_source, args.destination)
        else:
            run(args.binary, args.root, udp_proxy=args.udp_proxy)
        return 0
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        print(f"Strict server fixture failed. {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
