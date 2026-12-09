#!/usr/bin/env python3
"""Prepare a pinned native QUIC client checkout (Python 3.11+)."""

import argparse
from functools import cache
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tomllib


PROFILE = "tools/native-quic-profile"
HBB = Path("libs/hbb_common")
TOOLCHAIN = "+1.90.0"
FEATURE = "transport-v1"
QUINN = {"quinn", "quinn-proto", "quinn-udp"}
HBB_DEPS = ("rustls", "rustls-webpki", "quinn", "quinn-proto", "quinn-udp", "blocking")


class ProfileError(Exception):
    pass


@cache
def git_environment():
    local_vars = subprocess.check_output(["git", "rev-parse", "--local-env-vars"])
    excluded = set(local_vars.decode().split())
    return {key: value for key, value in os.environ.items() if key not in excluded}


def git(repo, *args, data=None):
    return subprocess.run(
        ["git", "--no-replace-objects", "-C", repo, *args],
        check=True, input=data, stdout=subprocess.PIPE, env=git_environment(),
    ).stdout


def gitlinks(repo, revision):
    if git(repo, "rev-parse", "HEAD").decode().strip() != revision:
        raise ProfileError(f"{repo} is checked out at a different revision than {revision}")
    if Path(os.fsdecode(git(repo, "rev-parse", "--show-toplevel").strip())) != repo:
        raise ProfileError(f"{repo} is missing its own Git checkout")

    pins = {repo: revision}
    for entry in git(repo, "ls-tree", "-rz", revision).split(b"\0"):
        if entry.startswith(b"160000 commit "):
            header, name = entry.split(b"\t", 1)
            pins.update(gitlinks(repo / os.fsdecode(name), header.split()[2].decode()))
    return pins


def check_status(pins, allowed):
    for repo in pins:
        status = git(
            repo, "status", "--porcelain=v1", "-z", "--untracked-files=all",
            "--ignored", "--ignore-submodules=dirty",
        )
        changes = set(status.rstrip(b"\0").split(b"\0")) if status else set()
        if changes != allowed.get(repo, set()):
            raise ProfileError(f"unexpected checkout changes in {repo} ({status!r})")


def apply_manifest(repo, patch, feature, dependencies=()):
    stat = git(repo, "apply", "--numstat", "-z", "-", data=patch)
    if not re.fullmatch(rb"[1-9][0-9]*\t0\tCargo\.toml\0", stat):
        raise ProfileError("profile patches must only add lines to Cargo.toml")
    path = repo / "Cargo.toml"
    if path.is_symlink() or not path.is_file():
        raise ProfileError(f"{path} must be a regular file")
    git(repo, "apply", "--check", "-", data=patch)
    expected = tomllib.loads(path.read_text(encoding="utf-8"))
    if FEATURE in expected["features"] or set(dependencies) & expected["dependencies"].keys():
        raise ProfileError(f"{path} already declares profile features or dependencies")
    expected["features"][FEATURE] = feature

    git(repo, "apply", "-", data=patch)
    actual = tomllib.loads(path.read_text(encoding="utf-8"))
    for name in dependencies:
        dependency = actual["dependencies"][name]
        if not isinstance(dependency, dict) or dependency.get("optional") is not True:
            raise ProfileError(f"profile dependency {name} must be optional")
        expected["dependencies"][name] = dependency
    if actual != expected:
        raise ProfileError(f"{path} changed outside the profile feature and dependencies")


def cargo(repo, *args):
    return subprocess.run(
        ["cargo", TOOLCHAIN, *args], cwd=repo, check=True, stdout=subprocess.PIPE,
        env=git_environment(),
    ).stdout


def check_graph(repo):
    version = cargo(repo, "-vV").decode().splitlines()
    host = next(line.split()[1] for line in version if line.startswith("host: "))
    for enabled in (False, True):
        features = ["--features", FEATURE] if enabled else []
        metadata = json.loads(cargo(
            repo, "metadata", "--locked", "--format-version", "1", "--filter-platform",
            host, *features,
        ))
        packages = {package["id"]: package for package in metadata["packages"]}
        nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
        workspace = {
            Path(packages[member]["manifest_path"]): member
            for member in metadata["workspace_members"]
        }
        app_id = workspace[repo / "Cargo.toml"]
        hbb_id = workspace[repo / HBB / "Cargo.toml"]
        app, hbb = nodes[app_id], nodes[hbb_id]

        kinds = {
            kind["kind"]
            for edge in app["deps"] if edge["pkg"] == hbb_id
            for kind in edge["dep_kinds"]
        }
        if kinds != {None, "build"}:
            raise ProfileError("expected normal and build dependencies on workspace hbb_common")
        if any((FEATURE in node["features"]) != enabled for node in (app, hbb)):
            raise ProfileError(f"unexpected app or hbb_common feature selection ({enabled=})")

        hbb_deps = {packages[edge["pkg"]]["name"] for edge in hbb["deps"]} & set(HBB_DEPS)
        if hbb_deps != (set(HBB_DEPS) if enabled else set()):
            raise ProfileError(f"unexpected hbb_common profile dependency edges ({enabled=})")

        # Workspace metadata can list reqwest's optional Quinn edge with HTTP/3 off.
        tree = cargo(
            repo, "tree", "--locked", "--target", host, "--package", packages[app_id]["name"],
            "--edges", "normal,build", "--prefix", "none", "--format", "{p}",
            "--color", "never", *features,
        ).decode()
        selected = set()
        for line in tree.splitlines():
            name, _, version = line.partition(" v")
            if name in QUINN:
                selected.add((name, version.split(" ", 1)[0]))
        if {name for name, _ in selected} != (QUINN if enabled else set()):
            raise ProfileError(f"unexpected selected Quinn packages ({enabled=})")
        versions = ",".join(f"{name}={version}" for name, version in sorted(selected))
        print(
            f"locked metadata and app tree {FEATURE}={'on' if enabled else 'off'} "
            f"target={host} quinn={versions or 'absent'}",
            flush=True,
        )


def prepare(source, revision, destination):
    if not re.fullmatch(r"[0-9a-f]{40}", revision):
        raise ProfileError("--rev must be a full 40-character app commit SHA")
    if git(source, "cat-file", "-t", revision).strip() != b"commit":
        raise ProfileError("--rev must name an app commit")
    if destination.is_symlink():
        raise ProfileError(f"destination already exists ({destination})")
    destination = destination.resolve()
    if destination.is_relative_to(source):
        raise ProfileError("destination must be outside the source working tree")
    destination.mkdir()

    git(destination, "init", "--quiet", "--template=")
    git(destination, "fetch", "--quiet", "--no-tags", "--no-recurse-submodules",
        "--depth=1", "--", source, revision)
    git(destination, "checkout", "--quiet", "--detach", revision)
    git(destination, "submodule", "update", "--init", "--recursive", "--checkout")

    pins = gitlinks(destination, revision)
    hbb = destination / HBB
    if hbb not in pins:
        raise ProfileError(f"{HBB} is missing its pinned Git submodule")
    check_status(pins, {})

    def profile_file(name):
        return git(destination, "show", f"{revision}:{PROFILE}/{name}")

    lock_path = destination / "Cargo.lock"
    if lock_path.is_symlink() or not lock_path.is_file():
        raise ProfileError(f"{lock_path} must be a regular file")
    app_features = [f"hbb_common/{FEATURE}"]
    enigo = tomllib.loads((destination / "libs/enigo/Cargo.toml").read_text(encoding="utf-8"))
    if "fenced-input" in enigo["features"]:
        app_features.append("enigo/fenced-input")
    app_features.extend((
        "windows/Win32_NetworkManagement_IpHelper",
        "windows/Win32_NetworkManagement_Ndis",
        "windows/Win32_Networking_WinSock",
        "windows/Win32_System_Power",
    ))
    apply_manifest(destination, profile_file("root.patch"), app_features)
    apply_manifest(hbb, profile_file("hbb.patch"), [f"dep:{dep}" for dep in HBB_DEPS], HBB_DEPS)
    lock = profile_file("Cargo.lock")
    lock_path.write_bytes(lock)
    allowed = {destination: {b" M Cargo.toml", b" M Cargo.lock"}, hbb: {b" M Cargo.toml"}}
    check_status(pins, allowed)
    print(f"app={revision} hbb_common={pins[hbb]} "
          f"lock_sha256={hashlib.sha256(lock).hexdigest()}", flush=True)

    check_graph(destination)
    if gitlinks(destination, revision) != pins or lock_path.read_bytes() != lock:
        raise ProfileError("the checkout pins or profile lock changed during Cargo validation")
    check_status(pins, allowed)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rev", required=True, help="full app commit SHA")
    parser.add_argument("--dest", type=Path, required=True, help="new checkout directory")
    args = parser.parse_args()
    source = Path(__file__).resolve().parents[2]
    try:
        prepare(source, args.rev, args.dest)
    except (ProfileError, OSError, ValueError, KeyError, StopIteration,
            subprocess.CalledProcessError) as error:
        sys.exit(f"native QUIC profile preparation failed ({error})")


if __name__ == "__main__":
    main()
