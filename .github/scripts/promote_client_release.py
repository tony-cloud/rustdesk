#!/usr/bin/env python3
"""Verify a TcDesk branch build and stage a release draft or the v1.5.11 iOS completion."""

import base64
from datetime import datetime, timezone
import hashlib
from http.client import HTTPException
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import tomllib
from urllib.error import HTTPError, URLError
from urllib.parse import quote, urlencode, urlsplit
from urllib.request import HTTPRedirectHandler, Request, build_opener
import zipfile

from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey


REPO = "tony-cloud/rustdesk"
SIGNING_PIN = Path("res/update/tcdesk-release.pub")
SIGNING_DOMAIN = b"TcDesk release checksums v1\norg.tonycloud.tcdesk\ntony-cloud/rustdesk\n"
DEFAULT_BRANCH = "master"
BUILD_WORKFLOW = ".github/workflows/flutter-tag.yml"
PROMOTER_SCRIPTS = {
    ".github/scripts/promote_client_release.py",
    ".github/scripts/test_promote_client_release.py",
}
PROMOTER_FILES = PROMOTER_SCRIPTS | {".github/workflows/release-promote.yml"}
RETRY_SOURCE = "285b0dd8da8ba04dc3d7341c3ce9c6bb646244ab"
APPLE_RETRY_SOURCE = "bab5e7020dd0119ef993409bb82b350fdc032798"
APPLE_RETRY_BRANCH = "tonycloud/web-policy-rkmpp-20261201"
APPLE_RETRY_PAYLOAD_COUNT = 34
PUBLISHED_RELEASE_ID = 493362601
PUBLISHED_ATTEMPT = 5
DEFERABLE = {"release-ios": ("iOS", "macos-latest"), "release-macos-x86_64": ("Intel Mac", "macos-15-intel")}
ARCHES = ("x86_64", "aarch64")
UPSTREAM_RISCV_JOB = "build / build rustdesk linux riscv64"
MACOS_NOTARY_STEP = "Notarize and verify macOS releases"
ANDROID_JOBS = (
    "build / build rustdesk android apk x86_64-linux-android",
    "build / build rustdesk android apk aarch64-linux-android",
    "build / build rustdesk android apk armv7-linux-androideabi",
    "build / build rustdesk android universal apk",
)
FLATPAK_MATRIX = "build / Build flatpak ${{ matrix.job.target }}${{ matrix.job.suffix }}"
APPIMAGE_MATRIX = "build / Build appimage ${{ matrix.job.target }}"
FLATPAK_JOBS = (
    "build / Build flatpak x86_64-unknown-linux-gnu",
    "build / Build flatpak x86_64-unknown-linux-gnu-sciter",
    "build / Build flatpak aarch64-unknown-linux-gnu",
)
REQUIRED_JOBS = {
    "validate",
    "windows-installer-preflight",
    "build / generate-sbom",
    "build / generate-bridge / generate_bridge (x86_64-unknown-linux-gnu, ubuntu-22.04, 3.22.3, bridge-artifact)",
    "build / generate-bridge / generate_bridge (x86_64-unknown-linux-gnu, ubuntu-22.04, 3.44.9, bridge-artifact-flutter-3.44)",
    "build / build-RustDeskTempTopMostWindow (windows-2022, x64) / build-RustDeskTempTopMostWindow",
    "build / build-RustDeskTempTopMostWindow (windows-11-arm, ARM64) / build-RustDeskTempTopMostWindow",
    "build / x86_64-pc-windows-msvc",
    "build / aarch64-pc-windows-msvc",
    "build / i686-pc-windows-msvc (windows-2022)",
    "build / build rustdesk ios ipa (aarch64, aarch64-apple-ios, macos-latest, arm64-ios)",
    "build / x86_64-apple-darwin",
    "build / aarch64-apple-darwin",
    "build / package-unsigned-desktop",
    "build / build rustdesk linux x86_64-unknown-linux-gnu",
    "build / build rustdesk linux aarch64-unknown-linux-gnu",
    "build / build-rustdesk-linux-sciter x86_64-unknown-linux-gnu",
    "build / build-rustdesk-linux-sciter armv7-unknown-linux-gnueabihf",
    "build / build tcdesk-cli linux i686-unknown-linux-gnu",
    "build / Build appimage x86_64-unknown-linux-gnu",
    "build / Build appimage aarch64-unknown-linux-gnu",
    *FLATPAK_JOBS,
    *ANDROID_JOBS,
}
REQUIRED_STEPS = {
    "build / x86_64-pc-windows-msvc": ("Test Windows MSI coexistence",),
    **{f"build / {arch}-apple-darwin": (MACOS_NOTARY_STEP,) for arch in ARCHES},
    **{name: ("Sign app APK", "Verify TcDesk APK identity and signer") for name in ANDROID_JOBS},
}
WRAPPER_PRODUCERS = {
    "release-sbom": "build / generate-sbom",
    "release-windows-sciter-x86": "build / i686-pc-windows-msvc (windows-2022)",
    "release-ios": "build / build rustdesk ios ipa (aarch64, aarch64-apple-ios, macos-latest, arm64-ios)",
    "release-unsigned-desktop": "build / package-unsigned-desktop",
    "release-archlinux": "build / build rustdesk linux x86_64-unknown-linux-gnu",
    "release-flatpak-x86_64-sciter": "build / Build flatpak x86_64-unknown-linux-gnu-sciter",
    "release-linux-cli-x86": "build / build tcdesk-cli linux i686-unknown-linux-gnu",
    **{f"release-windows-{arch}": f"build / {arch}-pc-windows-msvc" for arch in ARCHES},
    **{f"release-macos-{arch}": f"build / {arch}-apple-darwin" for arch in ARCHES},
    **{f"release-linux-{arch}": f"build / build rustdesk linux {arch}-unknown-linux-gnu" for arch in ARCHES},
    **{f"release-appimage-{arch}": f"build / Build appimage {arch}-unknown-linux-gnu" for arch in ARCHES},
    **{f"release-flatpak-{arch}": f"build / Build flatpak {arch}-unknown-linux-gnu" for arch in ARCHES},
    **{f"release-linux-sciter-{arch}": f"build / build-rustdesk-linux-sciter {arch}-unknown-linux-{abi}"
       for arch, abi in (("x86_64", "gnu"), ("armv7", "gnueabihf"))},
    **{f"release-android-{arch}": job
       for arch, job in zip(("x86_64", "aarch64", "armv7", "universal"), ANDROID_JOBS, strict=True)},
}
LOCAL_APPLE_TAG = "v1.5.13"
LOCAL_APPLE_WRAPPERS = {"release-ios", "release-macos-aarch64", "release-macos-x86_64"}
UPLOAD_ACTION = "actions/upload-artifact@043fb46d1a93c77aae656e7c1c64a875d1fc6a0a"
UPLOAD_RECEIPT = re.compile(
    r"Artifact (release-[a-z0-9_-]+) has been successfully uploaded! "
    r"Final size is ([1-9][0-9]{0,9}) bytes\. Artifact ID is ([1-9][0-9]{0,19})"
)
SHA = re.compile(r"[0-9a-f]{40}")
DIGEST = re.compile(r"sha256:[0-9a-f]{64}")
TAG = re.compile(r"v[0-9]+\.[0-9]+\.[0-9]+")
EXPECTED_PAYLOAD_COUNT = 45
MAX_RELEASE_ASSET_BYTES = 2 * 1024**3 - 1
MAX_ARCHIVE_BYTES = 4 * 1024**3
MAX_ZIP_DIRECTORY_BYTES = 64 * 1024
MAX_PROMOTION_BYTES = 10 * 1024**3
MAX_JOB_LOG_BYTES = 128 * 1024**2
MAX_JOB_LOG_LINE_BYTES = 1024**2
DISK_RESERVE_BYTES = 256 * 1024**2


class PromotionError(Exception):
    pass


def require(condition, message):
    if not condition:
        raise PromotionError(message)


def copy_exact(source, target, size, name):
    remaining = size
    while remaining:
        chunk = source.read(min(remaining, 1024 * 1024))
        require(chunk, f"{name} ended before its declared size")
        require(len(chunk) <= remaining, f"{name} exceeds its declared size")
        target.write(chunk)
        remaining -= len(chunk)
    require(not source.read(1), f"{name} exceeds its declared size")


def require_space(path, size, name):
    require(size + DISK_RESERVE_BYTES <= shutil.disk_usage(path).free,
            f"Insufficient runner disk space for {name}")


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


class GitHub:
    def __init__(self, token):
        self.token = token
        self.opener = build_opener(NoRedirect())

    def request(self, path, method="GET", data=None, headers=None, *, upload=False):
        host = "uploads.github.com" if upload else "api.github.com"
        request = Request(
            f"https://{host}/repos/{REPO}{path}",
            data=data,
            method=method,
            headers={
                "Accept": "application/vnd.github+json",
                "Authorization": f"Bearer {self.token}",
                "User-Agent": "tcdesk-release-promoter",
                "X-GitHub-Api-Version": "2022-11-28",
                **(headers or {}),
            },
        )
        return self.opener.open(request, timeout=120)

    def get(self, path, *, missing_ok=False):
        try:
            with self.request(path) as response:
                return json.load(response)
        except HTTPError as error:
            if missing_ok and error.code == 404:
                return None
            raise PromotionError(f"GET {path} failed with HTTP {error.code}") from None
        except URLError:
            raise PromotionError(f"GET {path} could not reach GitHub") from None

    def pages(self, path, key=None):
        page = 1
        count = 0
        total = None
        while True:
            response = self.get(f"{path}?per_page=100&page={page}")
            items = response[key] if key else response
            if key:
                if total is None:
                    total = response.get("total_count")
                count += len(items)
                require(type(total) is int and response.get("total_count") == total
                        and count <= total and (len(items) == 100 or count == total),
                        f"Incomplete or inconsistent pages for {path}")
            yield from items
            if len(items) < 100 or (key and count == total):
                return
            page += 1

    def download(self, artifact_id, size, output, *, release_asset=False):
        try:
            if release_asset:
                response = self.request(f"/releases/assets/{artifact_id}", headers={"Accept": "application/octet-stream"})
            else:
                response = self.request(f"/actions/artifacts/{artifact_id}/zip")
        except HTTPError as error:
            with error:
                url = error.headers.get("Location", "")
                parsed = urlsplit(url)
                require(
                    error.code == 302 and parsed.scheme == "https" and parsed.hostname
                    and parsed.username is None and parsed.password is None,
                    f"Artifact {artifact_id} download failed with HTTP {error.code}",
                )
            # GitHub returns a temporary download URL. Send the API token only to GitHub's API.
            try:
                response = self.opener.open(url, timeout=120)
            except (HTTPError, URLError):
                raise PromotionError(f"Artifact {artifact_id} download failed") from None
        except URLError:
            raise PromotionError(f"Artifact {artifact_id} download could not reach GitHub") from None

        with response, output.open("xb") as stream:
            copy_exact(response, stream, size, f"Artifact {artifact_id}")

    def job_log(self, job_id):
        try:
            return self.request(f"/actions/jobs/{job_id}/logs")
        except HTTPError as error:
            with error:
                url = error.headers.get("Location", "")
                parsed = urlsplit(url)
                require(
                    error.code == 302 and parsed.scheme == "https" and parsed.hostname
                    and parsed.username is None and parsed.password is None,
                    f"Job {job_id} log request failed with HTTP {error.code}",
                )
            try:
                return self.opener.open(url, timeout=120)
            except (HTTPError, URLError):
                raise PromotionError(f"Job {job_id} log download failed") from None
        except URLError:
            raise PromotionError(f"Job {job_id} log request could not reach GitHub") from None

    def post(self, path, values):
        try:
            with self.request(
                path, "POST", json.dumps(values).encode(), {"Content-Type": "application/json"}
            ) as response:
                return json.load(response)
        except HTTPError as error:
            raise PromotionError(f"POST {path} failed with HTTP {error.code}") from None
        except URLError:
            raise PromotionError(f"POST {path} could not reach GitHub") from None

    def patch(self, path, values):
        try:
            with self.request(
                path, "PATCH", json.dumps(values).encode(), {"Content-Type": "application/json"}
            ) as response:
                return json.load(response)
        except HTTPError as error:
            raise PromotionError(f"PATCH {path} failed with HTTP {error.code}") from None
        except URLError:
            raise PromotionError(f"PATCH {path} could not reach GitHub") from None

    def delete(self, path):
        try:
            with self.request(path, "DELETE"):
                return None
        except HTTPError as error:
            raise PromotionError(f"DELETE {path} failed with HTTP {error.code}") from None
        except URLError:
            raise PromotionError(f"DELETE {path} could not reach GitHub") from None

    def upload(self, release_id, file):
        path = f"/releases/{release_id}/assets?{urlencode({'name': file.name})}"
        headers = {
            "Content-Type": "application/octet-stream",
            "Content-Length": str(file.stat().st_size),
        }
        try:
            with file.open("rb") as stream, self.request(
                path, "POST", stream, headers, upload=True
            ) as response:
                return json.load(response)
        except HTTPError as error:
            raise PromotionError(f"Upload of {file.name} failed with HTTP {error.code}") from None
        except URLError:
            raise PromotionError(f"Upload of {file.name} could not reach GitHub") from None


def git(*args):
    result = subprocess.run(["git", "--no-replace-objects", *args], capture_output=True, text=True)
    require(result.returncode == 0, f"git {args[0]} failed for the requested release source")
    return result.stdout


def verify_source(source_sha, checkout_sha, default_sha, tag):
    require(git("rev-parse", "HEAD").strip() == checkout_sha, "Unexpected promoter checkout SHA")
    git("merge-base", "--is-ancestor", source_sha, checkout_sha)
    git("merge-base", "--is-ancestor", checkout_sha, default_sha)

    changes = git("diff", "--no-renames", "--raw", "-z", source_sha, checkout_sha, "--")
    entries = changes.rstrip("\0").split("\0") if changes else []
    for record, path in zip(entries[::2], entries[1::2], strict=True):
        old_mode, new_mode, _, _, status = record.removeprefix(":").split()
        addition = status == "A" and path in PROMOTER_FILES and new_mode == "100644"
        retry_update = (source_sha == RETRY_SOURCE and status == "M" and path in PROMOTER_SCRIPTS
                        and old_mode == new_mode == "100644")
        apple_update = (source_sha == APPLE_RETRY_SOURCE and status == "M" and path in PROMOTER_FILES
                        and old_mode == new_mode == "100644")
        require(addition or retry_update or apple_update, f"Unexpected source change {status} {path!r}")

    cargo = tomllib.loads(git("show", f"{source_sha}:Cargo.toml"))
    version = cargo["package"]["version"]
    require(tag == f"v{version}", f"Release tag {tag} does not match the source Cargo version {version}")
    pubspec = git("show", f"{source_sha}:flutter/pubspec.yaml")
    workflow = git("show", f"{source_sha}:.github/workflows/flutter-build.yml")
    flutter_versions = re.findall(r"^version: (.+)$", pubspec, re.MULTILINE)
    require(
        len(flutter_versions) == 1 and re.fullmatch(rf"{re.escape(version)}\+[0-9]+", flutter_versions[0]),
        "Flutter package version does not match the release tag",
    )
    require(re.findall(r"^  VERSION: (.+)$", workflow, re.MULTILINE) == [f'"{version}"'],
            "Build workflow version does not match the release tag")
    return version


def commit_ref(api, ref, *, missing_ok=False):
    value = api.get(f"/git/ref/{quote(ref, safe='/')}", missing_ok=missing_ok)
    if value is None:
        return None
    obj = value.get("object", {})
    sha = obj.get("sha", "")
    require(
        value.get("ref") == f"refs/{ref}" and obj.get("type") == "commit" and SHA.fullmatch(sha),
        f"{ref} must point directly to a commit",
    )
    return sha


def timestamp(value, description):
    try:
        date = datetime.fromisoformat(value)
        require(date.tzinfo is not None, f"Missing timezone for {description}")
        return date
    except (TypeError, ValueError):
        raise PromotionError(f"Invalid timestamp for {description}") from None


def verify_run(run, run_id, repo_id, workflow_id, source_sha, *, conclusion="success", local_apple=False):
    require(
        run.get("id") == run_id
        and run.get("workflow_id") == workflow_id and run.get("path") == BUILD_WORKFLOW
        and (run.get("repository") or {}).get("id") == repo_id
        and (run.get("head_repository") or {}).get("id") == repo_id
        and run.get("head_sha") == source_sha
        and run.get("event") == ("push" if local_apple else "workflow_dispatch")
        and (not local_apple or run.get("head_branch") == LOCAL_APPLE_TAG),
        "Build run does not match the release workflow, repository, event and source SHA",
    )
    if conclusion == "success":
        require(run.get("status") == "completed" and run.get("conclusion") == "success",
                "Build run must have completed successfully")
    else:
        require(run.get("status") == "completed" and run.get("conclusion"), "Build attempt is incomplete")
        require(conclusion is None or run["conclusion"] == conclusion, f"Expected build conclusion {conclusion!r}")
    require(type(run.get("run_attempt")) is int and run["run_attempt"] > 0,
            "Build run has no valid attempt number")
    branch = run.get("head_branch")
    require(isinstance(branch, str) and branch, "Build run has no branch")
    return run["run_attempt"], branch


def execution_fingerprint(job):
    fields = ("name", "run_id", "head_sha", "head_branch", "status", "conclusion", "started_at", "completed_at",
              "runner_id", "runner_name", "runner_group_name", "labels")
    step_fields = ("number", "name", "status", "conclusion", "started_at", "completed_at")
    steps = tuple(tuple(step.get(field) for field in step_fields) for step in job["steps"])
    group_id = job.get("runner_group_id")
    return tuple(job.get(field) for field in fields), 0 if group_id is None else group_id, steps


def is_fresh_execution(job, attempt_start, previous):
    name = job["name"]
    if name == "stage-release" and job["conclusion"] == "skipped":
        # A skipped stage has no runner and can have inverted start/completion timestamps.
        require(job.get("steps") == [] and job.get("runner_id") is None and job.get("runner_name") is None,
                "Skipped stage-release job unexpectedly has steps or a runner")
        return True
    start = timestamp(job.get("started_at"), f"job {job['id']} start")
    end = timestamp(job.get("completed_at"), f"job {job['id']} completion")
    require(start <= end, f"Invalid execution interval for job {job['id']}")
    if start >= attempt_start:
        return True
    # GitHub can assign retained jobs new IDs while preserving the earlier execution details.
    require(end < attempt_start and previous is not None
            and execution_fingerprint(job) == execution_fingerprint(previous),
            f"Job {name!r} neither ran in attempt {job['run_attempt']} nor matches its prior execution")
    return False


def verify_job_history(api, run_id, attempt, repo_id, workflow_id, source_sha, branch, *, conclusion="success",
                       apple_retry=False, local_apple=False):
    run_path = f"/actions/runs/{run_id}"
    expected_jobs = REQUIRED_JOBS | {"stage-release"}
    skipped_matrices = {UPSTREAM_RISCV_JOB}
    retry_matrices = {FLATPAK_MATRIX: ("Flatpak", FLATPAK_JOBS)}
    if local_apple:
        apple_jobs = {WRAPPER_PRODUCERS[name] for name in LOCAL_APPLE_WRAPPERS}
        expected_jobs -= apple_jobs
        # Job conditions can skip Apple matrices before GitHub expands their names.
        skipped_matrices.update(apple_jobs | {"build / build rustdesk ios ipa", "build / ${{ matrix.job.target }}"})
        retry_matrices[APPIMAGE_MATRIX] = ("AppImage", tuple(WRAPPER_PRODUCERS[f"release-appimage-{arch}"]
                                                            for arch in ARCHES))
    if apple_retry:
        expected_jobs.remove(WRAPPER_PRODUCERS["release-linux-cli-x86"])
    executions = {}
    selected = {}
    last_skipped_matrix = {}
    for number in range(1, attempt + 1):
        path = f"{run_path}/attempts/{number}"
        attempt_run = api.get(path)
        require(verify_run(attempt_run, run_id, repo_id, workflow_id, source_sha,
                           conclusion=conclusion if number == attempt else None, local_apple=local_apple) == (number, branch),
                f"Build attempt {number} does not match the current run")
        attempt_start = timestamp(attempt_run.get("run_started_at"), f"build attempt {number} start")
        seen = set()
        seen_names = set()
        for job in api.pages(f"{path}/jobs", "jobs"):
            name, job_id, origin = job.get("name"), job.get("id"), job.get("run_attempt")
            require((name in expected_jobs or name in skipped_matrices or name in retry_matrices)
                    and type(job_id) is int and job_id > 0 and job_id not in seen,
                    f"Unexpected or duplicate job {name!r} in build attempt {number}")
            seen.add(job_id)
            require(job.get("run_id") == run_id and job.get("head_sha") == source_sha
                    and job.get("head_branch") == branch and type(origin) is int and 0 < origin <= number
                    and job.get("status") == "completed" and job.get("conclusion"),
                    f"Invalid job {name!r} in build attempt {number}")
            if name in retry_matrices:
                require(origin == number < attempt and attempt_run["conclusion"] == "failure"
                        and job["conclusion"] == "skipped" and job.get("steps") == []
                        and job.get("runner_id", 0) is None and job.get("runner_name", "") is None,
                        f"Invalid skipped {retry_matrices[name][0]} matrix")
            if origin < number:
                require(executions.get(job_id) == job, f"Inconsistent prior job {name!r} in build attempt {number}")
                continue
            require(job_id not in executions and name not in seen_names,
                    f"Duplicate execution for job {name!r} in build attempt {number}")
            seen_names.add(name)
            executions[job_id] = job
            if name in retry_matrices:
                # A failed dependency can skip the matrix before GitHub expands it.
                last_skipped_matrix[name] = number
                continue
            if name in skipped_matrices:
                label = "The upstream RISC-V job" if name == UPSTREAM_RISCV_JOB else f"Job {name!r}"
                require(job["conclusion"] == "skipped" and job.get("steps") == []
                        and job.get("runner_id") is None and job.get("runner_name") is None,
                        f"{label} must be skipped without a runner or steps")
                continue
            if number == 1 or is_fresh_execution(job, attempt_start, selected.get(name)):
                selected[name] = job
        require(seen_names, f"Missing job executions in build attempt {number}")

    require(set(selected) == expected_jobs,
            f"Missing build jobs: {', '.join(sorted(expected_jobs - selected.keys()))}")
    for matrix, number in last_skipped_matrix.items():
        label, jobs = retry_matrices[matrix]
        require(all(selected[name]["run_attempt"] > number for name in jobs),
                f"All {label} jobs must run after the skipped matrix")
    eligible = {WRAPPER_PRODUCERS[wrapper]: wrapper for wrapper in DEFERABLE} if conclusion == "failure" else {}
    deferred = set()
    for name, job in selected.items():
        if name in eligible and job["conclusion"] == "cancelled":
            wrapper = eligible[name]
            # GitHub reports zero and empty strings for unassigned runners on this build.
            require(all(record["conclusion"] == "cancelled" and record.get("steps") == []
                        and record.get("labels") == [DEFERABLE[wrapper][1]]
                        and record.get("runner_id") == record.get("runner_group_id") == 0
                        and record.get("runner_name") == record.get("runner_group_name") == ""
                        for record in executions.values() if record["name"] == name),
                    f"Cancelled {name!r} must have no runner or steps in any attempt")
            deferred.add(wrapper)
            continue
        expected = "skipped" if name == "stage-release" else "success"
        require(
            job.get("conclusion") == expected,
            f"Job {name!r} must be {expected} in its latest execution (attempt {job['run_attempt']})",
        )
        for label in REQUIRED_STEPS.get(name, ()):
            step = successful_step(job, label)
            if label == MACOS_NOTARY_STEP:
                upload = successful_step(job, "Upload release assets")
                require(type(step.get("number")) is int and type(upload.get("number")) is int
                        and 0 < step["number"] < upload["number"],
                        f"Job {name!r} must notarize macOS downloads before upload")
    require(not eligible or deferred, "No Apple jobs eligible for deferral")
    return attempt_run, selected, deferred


def successful_step(job, label):
    steps = [step for step in job.get("steps", []) if step.get("name") == label]
    require(len(steps) == 1 and steps[0].get("status") == "completed"
            and steps[0].get("conclusion") == "success", f"Job {job['name']!r} must pass {label!r}")
    return steps[0]


def expected_assets(version):
    prefix = f"tcdesk-{version}"
    cli = f"tcdesk-cli-{version}"
    host = f"tcdesk-host-{version}-linux"
    assets = {
        "release-sbom": ({"tcdesk.sbom.json"},),
        "release-windows-sciter-x86": ({f"{prefix}-x86-sciter.exe", f"{cli}-windows-x86.exe"},),
        "release-ios": ({f"{prefix}-aarch64-unsigned.ipa"},),
        "release-unsigned-desktop": ({f"{prefix}-unsigned.tar.gz"},),
        "release-archlinux": ({f"{prefix}-0-x86_64.pkg.tar.zst"},),
        "release-flatpak-x86_64-sciter": ({f"{prefix}-x86_64-sciter.flatpak"},),
        "release-linux-cli-x86": ({f"{cli}-linux-x86.tar.gz", f"{cli}-linux-x86.deb", f"{host}-x86.deb"},),
    }
    for arch in ARCHES:
        stem = f"{prefix}-{arch}"
        assets[f"release-windows-{arch}"] = ({f"{stem}.exe", f"{stem}.msi", f"{cli}-windows-{arch}.exe"},)
        assets[f"release-macos-{arch}"] = ({f"{stem}.dmg", f"{cli}-macos-{arch}.zip"},)
        assets[f"release-linux-{arch}"] = ({
            f"{stem}.deb", f"{prefix}-0.{arch}.rpm", f"{prefix}-0.{arch}-suse.rpm",
            f"{cli}-linux-{arch}.tar.gz", f"{cli}-linux-{arch}.deb", f"{host}-{arch}.deb",
        },)
        assets[f"release-appimage-{arch}"] = ({f"{stem}.AppImage"},)
        assets[f"release-flatpak-{arch}"] = ({f"{stem}.flatpak"},)
    for arch in ("x86_64", "aarch64", "armv7", "universal"):
        assets[f"release-android-{arch}"] = ({f"{prefix}-{arch}-signed.apk"},)
    assets["release-linux-sciter-x86_64"] = ({f"{prefix}-x86_64-sciter.deb"},)
    assets["release-linux-sciter-armv7"] = ({
        f"{prefix}-armv7-sciter.deb", f"{cli}-linux-armv7.tar.gz", f"{cli}-linux-armv7.deb", f"{host}-armv7.deb",
    },)
    return assets


def apple_retry_assets():
    # The pinned v1.5.11 build predates standalone Linux CLI packages and the CLI rename.
    assets = expected_assets("1.5.11")
    del assets["release-linux-cli-x86"]
    assets["release-windows-sciter-x86"] = ({"tcdesk-1.5.11-x86-sciter.exe"},)
    assets["release-linux-sciter-armv7"] = ({"tcdesk-1.5.11-armv7-sciter.deb"},)
    for arch in ARCHES:
        stem = f"tcdesk-1.5.11-{arch}"
        assets[f"release-windows-{arch}"] = ({f"{stem}.exe", f"{stem}.msi", f"rustdesk-cli-1.5.11-windows-{arch}.exe"},)
        assets[f"release-macos-{arch}"] = ({f"{stem}.dmg", f"rustdesk-cli-1.5.11-macos-{arch}.zip"},)
        assets[f"release-linux-{arch}"] = ({
            f"{stem}.deb", f"tcdesk-1.5.11-0.{arch}.rpm", f"tcdesk-1.5.11-0.{arch}-suse.rpm",
            f"rustdesk-cli-1.5.11-linux-{arch}.tar.gz",
        },)
    return assets


def verify_artifacts(artifacts, expected, run_id, repo_id, source_sha, branch, attempt_start=None):
    release_artifacts = {}
    ids = set()
    for artifact in artifacts:
        name = artifact["name"]
        if not name.startswith("release-"):
            continue
        require(name in expected and name not in release_artifacts, f"Unexpected or duplicate artifact {name!r}")
        artifact_id = artifact.get("id")
        size = artifact.get("size_in_bytes")
        run = artifact.get("workflow_run") or {}
        require(
            type(artifact_id) is int and artifact_id > 0 and artifact_id not in ids
            and artifact.get("expired") is False
            and DIGEST.fullmatch(artifact.get("digest") or "")
            and run.get("id") == run_id and run.get("head_sha") == source_sha
            and run.get("head_branch") == branch and run.get("repository_id") == repo_id
            and run.get("head_repository_id") == repo_id,
            f"Artifact {name!r} is expired, lacks a digest, or does not match the release run",
        )
        require(type(size) is int and 0 < size <= MAX_ARCHIVE_BYTES,
                f"Artifact {name!r} has an invalid or oversized ZIP")
        created_at = timestamp(artifact.get("created_at"), name)
        require(created_at <= datetime.now(timezone.utc), f"Artifact {name!r} has a future creation time")
        if attempt_start is not None:
            require(attempt_start <= created_at, f"Artifact {name!r} was not created during the current attempt")
        release_artifacts[name] = artifact
        ids.add(artifact_id)
    require(set(release_artifacts) == set(expected),
            f"Missing release artifacts: {', '.join(sorted(expected.keys() - release_artifacts.keys()))}")
    require(sum(artifact["size_in_bytes"] for artifact in release_artifacts.values()) <= MAX_PROMOTION_BYTES,
            "Release artifact ZIPs exceed the promotion size limit")
    return release_artifacts


def artifact_inventory(artifacts):
    return {name: (artifact["id"], artifact["size_in_bytes"], artifact["digest"])
            for name, artifact in artifacts.items()}


def upload_windows(job, wrappers):
    job_id = job["id"]
    start = timestamp(job.get("started_at"), f"job {job_id} start")
    end = timestamp(job.get("completed_at"), f"job {job_id} completion")
    label = "Upload deb" if wrappers[0].startswith("release-linux-sciter-") else "Upload release assets"
    steps = [step for step in job["steps"] if step.get("name") == label]
    numbers = [step.get("number") for step in steps]
    require(all(type(number) is int and number > 0 for number in numbers)
            and numbers == sorted(set(numbers)), f"Invalid upload steps for job {job_id}")
    passed = [step for step in steps if step.get("status") == "completed" and step.get("conclusion") == "success"]
    require(len(passed) == len(wrappers), f"Unexpected successful upload steps for job {job_id}")
    if job["name"] in ANDROID_JOBS:
        verify = successful_step(job, "Verify TcDesk APK identity and signer")
        require(len(steps) == 2 and steps[0] == passed[0] and steps[1].get("conclusion") == "skipped"
                and type(verify.get("number")) is int and steps[0]["number"] == verify["number"] + 1,
                f"Job {job_id} must upload the verified signed APK")
    windows = {}
    for name, step in zip(wrappers, passed, strict=True):
        description = f"{name!r} upload step in job {job_id}"
        step_start = timestamp(step.get("started_at"), f"{description} start")
        step_end = timestamp(step.get("completed_at"), f"{description} completion")
        require(start <= step_start <= step_end <= end, f"Invalid interval for {description}")
        windows[name] = (step_start, step_end)
    return start, end, windows


def job_log_lines(stream, job_id):
    content_length = stream.getheader("Content-Length")
    size = 0
    while line := stream.readline(MAX_JOB_LOG_LINE_BYTES + 1):
        size += len(line)
        require(len(line) <= MAX_JOB_LOG_LINE_BYTES and size <= MAX_JOB_LOG_BYTES,
                f"Job {job_id} log exceeds the size limit")
        require(line.endswith(b"\n"), f"Job {job_id} log is truncated")
        encoding = "utf-8-sig" if size == len(line) else "utf-8"
        yield line.decode(encoding).rstrip("\r\n")
    require(content_length is None or content_length == str(size), f"Job {job_id} log is truncated")


def verify_upload_receipts(api, job_id, windows, artifacts):
    invocations = set()
    receipts = set()
    header = None
    wrapper = None
    try:
        with api.job_log(job_id) as stream:
            for line in job_log_lines(stream, job_id):
                logged_at, _, message = line.partition(" ")
                if message.startswith(("##[group]Run ", "##[group]Post Run ")):
                    header = logged_at if message == f"##[group]Run {UPLOAD_ACTION}" else None
                    wrapper = None
                elif header is not None and message == "##[endgroup]":
                    header = None
                elif header is not None and message.startswith("  name: "):
                    name = message.removeprefix("  name: ")
                    if name in windows:
                        start, end = windows[name]
                        invoked = timestamp(header, f"job {job_id} upload invocation").replace(microsecond=0)
                        require(wrapper is None and name not in invocations and start <= invoked <= end,
                                f"Ambiguous or misplaced upload invocation for {name!r} in job {job_id}")
                        wrapper = name
                        invocations.add(name)
                elif receipt := UPLOAD_RECEIPT.fullmatch(message):
                    name, size, artifact_id = receipt.groups()
                    require(name == wrapper and header is None and name not in receipts,
                            f"Ambiguous or misplaced upload receipt for {name!r} in job {job_id}")
                    start, end = windows[name]
                    time = timestamp(logged_at, f"job {job_id} upload receipt").replace(microsecond=0)
                    artifact = artifacts[name]
                    require(start <= time <= end and int(size) == artifact["size_in_bytes"]
                            and int(artifact_id) == artifact["id"],
                            f"Upload receipt for {name!r} does not match job {job_id} and its artifact")
                    receipts.add(name)
    except (UnicodeDecodeError, OSError, HTTPException):
        raise PromotionError(f"Could not read the complete log for job {job_id}") from None
    require(receipts == windows.keys(), f"Missing upload receipts in job {job_id}")


def verify_producers(api, artifacts, selected, deferred, *, apple_retry=False):
    expected = WRAPPER_PRODUCERS.keys() - deferred
    if apple_retry:
        expected.remove("release-linux-cli-x86")
    require(artifacts.keys() == expected, "Release wrapper producer map is incomplete")
    wrappers_by_job = {}
    # The Arch Linux upload follows the deb/rpm upload in the same Linux x86_64 job.
    for name in sorted(artifacts, key=lambda name: (name == "release-archlinux", name)):
        wrappers_by_job.setdefault(WRAPPER_PRODUCERS[name], []).append(name)
    for job_name, wrappers in wrappers_by_job.items():
        job = selected[job_name]
        start, end, windows = upload_windows(job, wrappers)
        for name in wrappers:
            created = timestamp(artifacts[name].get("created_at"), name)
            require(start <= created <= end, f"Artifact {name!r} was not created during job {job['id']}")
        verify_upload_receipts(api, job["id"], windows, artifacts)


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def extract_archive(archive, output, variants, name, remaining):
    # ZipFile loads the whole central directory. Read the bounded ZIP or ZIP64 end record first.
    with archive.open("rb") as raw:
        directory = zipfile._EndRecData(raw)
    require(
        directory is not None and 0 < directory[zipfile._ECD_SIZE] <= MAX_ZIP_DIRECTORY_BYTES
        and 0 < directory[zipfile._ECD_ENTRIES_TOTAL] <= max(map(len, variants)),
        f"Artifact {name!r} has an invalid or oversized ZIP directory",
    )
    with zipfile.ZipFile(archive) as zipped:
        files = zipped.infolist()
        filenames = {file.filename for file in files}
        require(len(filenames) == len(files) and filenames in variants,
                f"Artifact {name!r} has missing, unexpected or duplicate ZIP entries")
        for file in files:
            mode = stat.S_IFMT(file.external_attr >> 16)
            require(
                file.filename == file.orig_filename and not file.is_dir()
                and mode in (0, stat.S_IFREG) and not file.external_attr & 0x10
                and file.compress_type in (zipfile.ZIP_DEFLATED, zipfile.ZIP_STORED),
                f"Artifact {name!r} contains an invalid ZIP entry {file.filename!r}",
            )
            require(0 < file.file_size <= MAX_RELEASE_ASSET_BYTES,
                    f"Release asset {file.filename!r} has an invalid or oversized uncompressed size")

        total = sum(file.file_size for file in files)
        require(total <= remaining, "Extracted release assets exceed the promotion size limit")
        require_space(output, total, f"expanded {name!r}")
        for file in files:
            destination = output / file.filename
            require(not destination.exists(), f"Duplicate release asset {file.filename!r}")
            with zipped.open(file) as source, destination.open("xb") as target:
                copy_exact(source, target, file.file_size, file.filename)
        return total


def release_key():
    encoded = os.environ.pop("TCDESK_RELEASE_ED25519_SEED_BASE64", "")
    try:
        seed = base64.b64decode(encoded, validate=True)
    except ValueError:
        raise PromotionError("Invalid release signing seed encoding") from None
    require(len(seed) == 32 and base64.b64encode(seed).decode("ascii") == encoded,
            "Configure a base64-encoded 32-byte release signing seed")
    key = Ed25519PrivateKey.from_private_bytes(seed)
    public = key.public_key().public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw)
    pin = base64.b64encode(public)
    require(SIGNING_PIN.read_bytes() in (pin + b"\n", pin + b"\r\n"),
            "Release signing key does not match the pinned public key")
    return key


def signed_assets(key, tag, payloads, output, *, expected_count=EXPECTED_PAYLOAD_COUNT):
    files = sorted(payloads, key=lambda path: path.name.encode("ascii"))
    require(len(files) == len({file.name for file in files}) == expected_count,
            f"Expected {expected_count} distinct release assets, found {len(files)}")
    sums = output / "SHA256SUMS"
    signature = output / "SHA256SUMS.sig"
    hashes = {file.name: sha256(file) for file in files}
    sums.write_bytes("".join(f"{digest}  {name}\n" for name, digest in hashes.items()).encode("ascii"))
    message = SIGNING_DOMAIN + tag.encode("utf-8") + b"\n" + sums.read_bytes()
    signature.write_bytes(base64.b64encode(key.sign(message)) + b"\n")
    assets = {file.name: (file, f"sha256:{hashes[file.name]}") for file in files}
    for file in (sums, signature):
        assets[file.name] = (file, f"sha256:{sha256(file)}")
    return assets


def prepare_assets(api, artifacts, expected, work, key, tag, expected_count):
    output = work / "assets"
    output.mkdir()
    remaining = MAX_PROMOTION_BYTES
    for name, artifact in sorted(artifacts.items()):
        archive = work / "artifact.zip"
        size = artifact["size_in_bytes"]
        require_space(work, size, f"{name!r} ZIP")
        api.download(artifact["id"], size, archive)
        require(archive.stat().st_size == size, f"ZIP size mismatch for {name!r}")
        require(f"sha256:{sha256(archive)}" == artifact["digest"], f"ZIP SHA-256 mismatch for {name!r}")
        remaining -= extract_archive(archive, output, expected[name], name, remaining)
        archive.unlink()
    return signed_assets(key, tag, output.iterdir(), output, expected_count=expected_count)


def provenance(run_id, attempt, source_sha):
    return f"<!-- tcdesk-release-promoter repo={REPO} run={run_id} attempt={attempt} sha={source_sha} -->"


def draft_notes(marker, run_id, attempt, source_sha, deferred):
    cli = "rustdesk-cli" if deferred else "tcdesk-cli"
    apple = ("Apple notarized the included macOS downloads." if deferred
             else "Apple notarized the signed macOS DMGs and terminal CLI binaries.")
    if "release-ios" not in deferred:
        apple += " Sign the unsigned iOS IPA for your device before installing it."
    if deferred:
        guide = f"https://github.com/{REPO}/blob/{source_sha}/docs/tcdesk-managed-service.md"
        apple += "\n\nDeferred downloads (builds pending)\n\n" + "\n".join(
            f"- {DEFERABLE[wrapper][0]} ({', '.join(f'`{name}`' for name in sorted(names))})"
            for wrapper, names in sorted(deferred.items())
        )
        apple += f"""

On first startup the installed desktop service requests enrollment from the built-in management server, even when **Managed service** is off. A system administrator approves enrollment. The service applies signed settings automatically and keeps the last verified settings offline.

A device administrator can [authorize a separate password for system administrators]({guide}#authorize-a-fleet-password-before-enrollment) before enrollment. Only verified, authorized requests offer password setup. Approval grants no tenant access.

Follow the [migration and image procedure]({guide}#move-or-restore-one-device) before moving, restoring or cloning a device."""
    return f"""{marker}
TcDesk build from commit `{source_sha}`. [Actions run {run_id}, attempt {attempt}](https://github.com/{REPO}/actions/runs/{run_id}/attempts/{attempt}).

For an interactive terminal, download `{cli}` for your OS and architecture. See the [CLI instructions](https://github.com/{REPO}/blob/{source_sha}/docs/client-release.md#interactive-terminal).

Check the downloaded package against `SHA256SUMS`. Android APKs are signed with the TcDesk release key. Windows EXE and MSI packages are unsigned.

{apple}

Older builds may contain a shared offline password recoverable from the installer. Check the host access settings for this build before deployment. [Client release notes](https://github.com/{REPO}/blob/{source_sha}/docs/client-release.md).
"""


def verify_draft(release, tag, marker):
    require(
        release.get("tag_name") == tag and release.get("draft") is True
        and release.get("prerelease") is False and (release.get("body") or "").splitlines().count(marker) == 1,
        f"Release {tag} already exists without this draft's provenance",
    )
    release_id = release.get("id")
    require(isinstance(release_id, int) and release_id > 0, f"Invalid release ID for {tag}")
    return release_id


def find_draft(api, tag, marker):
    releases = [release for release in api.pages("/releases") if release.get("tag_name") == tag]
    require(len(releases) <= 1, f"Multiple releases already use tag {tag}")
    return verify_draft(releases[0], tag, marker) if releases else None


def verify_release_asset(asset, name, files):
    require(asset.get("name") == name and name in files, f"Unexpected release asset {name!r}")
    file, digest = files[name]
    require(asset.get("state") == "uploaded" and asset.get("size") == file.stat().st_size
            and asset.get("digest") == digest, f"Release asset {name!r} has a different size, digest or state")


def release_assets(api, release_id, files):
    existing = set()
    for asset in api.pages(f"/releases/{release_id}/assets"):
        name = asset["name"]
        require(name not in existing, f"Duplicate release asset {name!r}")
        verify_release_asset(asset, name, files)
        existing.add(name)
    return existing


def check_tag(api, tag, source_sha, *, missing_ok=False):
    tag_sha = commit_ref(api, f"tags/{tag}", missing_ok=missing_ok)
    require(tag_sha is None or tag_sha == source_sha, f"Tag {tag} already points to {tag_sha}")
    return tag_sha


def stage_draft(api, source_sha, tag, files, marker, notes, verify_current_run, *, tag_build=False):
    release_id = find_draft(api, tag, marker)
    tag_sha = check_tag(api, tag, source_sha, missing_ok=True) if not tag_build else source_sha
    if release_id is not None:
        require(tag_sha is not None, f"Existing draft for {tag} has no tag")
        existing = release_assets(api, release_id, files)
    else:
        existing = set()

    verify_current_run()
    if release_id is None:
        if tag_sha is None:
            api.post("/git/refs", {"ref": f"refs/tags/{tag}", "sha": source_sha})
        if not tag_build:
            check_tag(api, tag, source_sha)
        release = api.post("/releases", {
            "tag_name": tag,
            "target_commitish": source_sha,
            "name": f"TcDesk {tag}",
            "body": notes,
            "draft": True,
            "prerelease": False,
        })
        release_id = verify_draft(release, tag, marker)

    for name, (file, _) in files.items():
        if name in existing:
            continue
        release = api.get(f"/releases/{release_id}")
        require(verify_draft(release, tag, marker) == release_id, "Draft release ID changed")
        verify_release_asset(api.upload(release_id, file), name, files)

    if tag_build:
        verify_current_run()
    else:
        check_tag(api, tag, source_sha)
    release = api.get(f"/releases/{release_id}")
    require(verify_draft(release, tag, marker) == release_id, "Draft release ID changed")
    require(release_assets(api, release_id, files) == set(files), "Draft release assets are incomplete")
    return release_id


def verify_ios_release(api, run_id, source_sha, tag):
    require(check_tag(api, tag, source_sha) == source_sha, "Missing published release tag")
    release = api.get(f"/releases/tags/{tag}")
    markers = [line for line in (release.get("body") or "").splitlines() if "<!-- tcdesk-release-promoter" in line]
    require(release.get("id") == PUBLISHED_RELEASE_ID and release.get("tag_name") == tag
            and release.get("target_commitish") == source_sha and release.get("draft") is False
            and release.get("prerelease") is False and release.get("published_at")
            and markers == [provenance(run_id, PUBLISHED_ATTEMPT, source_sha)],
            "Published release does not match the pinned v1.5.11 promotion")


def stage_ios_files(api, run_id, source_sha, tag, files, ipa, work, key, verify_current_run):
    # Re-sign the original 33 downloads separately so both published checksum files must match byte for byte.
    completion = (ipa, "SHA256SUMS", "SHA256SUMS.sig")
    previous = signed_assets(key, tag, (file for name, (file, _) in files.items() if name not in completion),
                             work, expected_count=APPLE_RETRY_PAYLOAD_COUNT - 1)
    require(release_assets(api, PUBLISHED_RELEASE_ID, previous) == set(previous),
            "Published release assets are incomplete")
    verify_ios_release(api, run_id, source_sha, tag)
    verify_current_run()
    output = Path(os.environ["RUNNER_TEMP"]) / "tcdesk-ios-completion"
    output.mkdir()
    for name in completion:
        files[name][0].rename(output / name)


def promote(api, run_id, source_sha, checkout_sha, tag, work, key, *, defer_apple=False, stage_ios_completion=False):
    if stage_ios_completion:
        require(not defer_apple and (run_id, source_sha, tag) == (51087604883, APPLE_RETRY_SOURCE, "v1.5.11"),
                "iOS completion requires the pinned v1.5.11 build without Apple deferral")
    if defer_apple:
        require((run_id, source_sha, tag) == (51087604883, APPLE_RETRY_SOURCE, "v1.5.11"),
                "Apple deferral is restricted to the pinned v1.5.11 build")
    apple_retry = defer_apple or stage_ios_completion
    conclusion = "failure" if defer_apple else "success"
    repo = api.get("")
    require(repo.get("full_name") == REPO and repo.get("default_branch") == DEFAULT_BRANCH,
            f"Promotion requires the default branch of {REPO}")
    workflow = api.get(f"/actions/workflows/{Path(BUILD_WORKFLOW).name}")
    require(workflow.get("path") == BUILD_WORKFLOW, "Unexpected release build workflow")
    repo_id, workflow_id = repo["id"], workflow["id"]
    run_path = f"/actions/runs/{run_id}"
    run = api.get(run_path)
    attempt, branch = verify_run(run, run_id, repo_id, workflow_id, source_sha, conclusion=conclusion)
    attempt_path = f"{run_path}/attempts/{attempt}"
    attempt_run, selected, deferred = verify_job_history(
        api, run_id, attempt, repo_id, workflow_id, source_sha, branch, conclusion=conclusion, apple_retry=apple_retry)
    attempt_start = timestamp(attempt_run.get("run_started_at"), "build attempt start")
    require(run.get("run_started_at") == attempt_run.get("run_started_at"),
            "Build attempt start does not match the current run")

    require(commit_ref(api, f"heads/{branch}") == source_sha, "Build source branch moved")
    default_sha = commit_ref(api, f"heads/{DEFAULT_BRANCH}")
    version = verify_source(source_sha, checkout_sha, default_sha, tag)
    marker = provenance(run_id, attempt, source_sha)
    if stage_ios_completion:
        require(branch == APPLE_RETRY_BRANCH and checkout_sha == default_sha
                and selected[WRAPPER_PRODUCERS["release-ios"]]["run_attempt"] > PUBLISHED_ATTEMPT,
                "iOS completion requires a new iOS build on the pinned branch and the current master checkout")
        verify_ios_release(api, run_id, source_sha, tag)
    else:
        find_draft(api, tag, marker)
        check_tag(api, tag, source_sha, missing_ok=True)

    expected = apple_retry_assets() if apple_retry else expected_assets(version)
    payload_count = APPLE_RETRY_PAYLOAD_COUNT if apple_retry else EXPECTED_PAYLOAD_COUNT
    pending = {wrapper: expected.pop(wrapper)[0] for wrapper in deferred}
    artifact_path = f"{run_path}/artifacts"
    metadata_args = (expected, run_id, repo_id, source_sha, branch, attempt_start if attempt == 1 else None)
    artifacts = verify_artifacts(api.pages(artifact_path, "artifacts"), *metadata_args)
    inventory = artifact_inventory(artifacts)
    if attempt > 1 or deferred:
        verify_producers(api, artifacts, selected, deferred, apple_retry=apple_retry)
    files = prepare_assets(api, artifacts, expected, work, key, tag, payload_count - sum(map(len, pending.values())))

    latest_attempt = api.get(attempt_path)
    require(verify_run(latest_attempt, run_id, repo_id, workflow_id, source_sha, conclusion=conclusion) == (attempt, branch)
            and latest_attempt.get("run_started_at") == attempt_run.get("run_started_at"),
            "Build attempt changed during artifact verification")
    require(commit_ref(api, f"heads/{branch}") == source_sha, "Build source branch moved")
    git("merge-base", "--is-ancestor", checkout_sha, commit_ref(api, f"heads/{DEFAULT_BRANCH}"))
    latest_artifacts = verify_artifacts(api.pages(artifact_path, "artifacts"), *metadata_args)
    require(artifact_inventory(latest_artifacts) == inventory, "Release artifact inventory changed during verification")

    def verify_current_run():
        latest = api.get(run_path)
        require(verify_run(latest, run_id, repo_id, workflow_id, source_sha, conclusion=conclusion) == (attempt, branch)
                and latest.get("run_started_at") == attempt_run.get("run_started_at"),
                "Build attempt changed during artifact verification")

    if stage_ios_completion:
        require(commit_ref(api, f"heads/{DEFAULT_BRANCH}") == checkout_sha, "Promoter branch moved")
        ipa, = expected["release-ios"][0]
        stage_ios_files(api, run_id, source_sha, tag, files, ipa, work, key, verify_current_run)
        print(f"Verified {ipa} and signed checksums for all {payload_count} downloads from build {run_id}/{attempt}.")
        return

    notes = draft_notes(marker, run_id, attempt, source_sha, pending)
    release_id = stage_draft(api, source_sha, tag, files, marker, notes, verify_current_run)
    print(f"Verified draft release {release_id} for {tag} with {len(files)} assets from build {run_id}/{attempt}.")
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8") as stream:
            stream.write(f"[Draft release](https://github.com/{REPO}/releases/edit/{tag}) ({len(files)} assets)\n\n")
            stream.write(f"Build run {run_id}, attempt {attempt}, commit `{source_sha}`.\n\n")
            stream.write("| Wrapper | Artifact ID | Producer job ID | Producer attempt |\n"
                         "| --- | --- | --- | --- |\n")
            for name, (artifact_id, _, _) in sorted(inventory.items()):
                job = selected[WRAPPER_PRODUCERS[name]]
                stream.write(f"| `{name}` | {artifact_id} | {job['id']} | {job['run_attempt']} |\n")


def main():
    require(os.environ.get("GITHUB_REPOSITORY") == REPO
            and os.environ.get("GITHUB_REF") == f"refs/heads/{DEFAULT_BRANCH}"
            and os.environ.get("GITHUB_EVENT_NAME") == "workflow_dispatch",
            f"Dispatch promotion from the default branch of {REPO}")
    run_id = os.environ.get("RELEASE_RUN_ID", "")
    source_sha = os.environ.get("RELEASE_SOURCE_SHA", "")
    checkout_sha = os.environ.get("GITHUB_SHA", "")
    tag = os.environ.get("RELEASE_TAG", "")
    defer_apple = os.environ.get("RELEASE_DEFER_APPLE", "false")
    require(defer_apple in ("true", "false"), "Invalid Apple deferral setting")
    stage_ios_completion = os.environ.get("RELEASE_STAGE_IOS_COMPLETION", "false")
    require(stage_ios_completion in ("true", "false"), "Invalid iOS completion setting")
    token = os.environ.get("GH_TOKEN")
    require(re.fullmatch(r"[1-9][0-9]*", run_id), "Enter a numeric release workflow run ID")
    require(SHA.fullmatch(source_sha) and SHA.fullmatch(checkout_sha), "Enter a full lowercase commit SHA")
    require(TAG.fullmatch(tag), "Enter a release tag in the form vX.Y.Z")
    require(token, "GitHub Actions did not provide the promotion token")
    with tempfile.TemporaryDirectory(prefix="tcdesk-release-", dir=os.environ.get("RUNNER_TEMP")) as work:
        promote(GitHub(token), int(run_id), source_sha, checkout_sha, tag, Path(work), release_key(),
                defer_apple=defer_apple == "true", stage_ios_completion=stage_ios_completion == "true")


if __name__ == "__main__":
    try:
        main()
    except (PromotionError, zipfile.BadZipFile, OSError, KeyError, TypeError, ValueError) as error:
        print(f"Promotion failed: {error}", file=sys.stderr)
        sys.exit(1)
