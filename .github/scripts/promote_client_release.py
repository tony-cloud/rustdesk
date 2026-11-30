#!/usr/bin/env python3
"""Verify a completed TcDesk branch build and stage its assets as a draft."""

from datetime import datetime, timezone
import hashlib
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


REPO = "tony-cloud/rustdesk"
DEFAULT_BRANCH = "master"
BUILD_WORKFLOW = ".github/workflows/flutter-tag.yml"
PROMOTER_FILES = {
    ".github/workflows/release-promote.yml",
    ".github/scripts/promote_client_release.py",
    ".github/scripts/test_promote_client_release.py",
}
ARCHES = ("x86_64", "aarch64")
ANDROID_JOBS = (
    "build / build rustdesk android apk x86_64-linux-android",
    "build / build rustdesk android apk aarch64-linux-android",
    "build / build rustdesk android apk armv7-linux-androideabi",
    "build / build rustdesk android universal apk",
)
REQUIRED_JOBS = {
    "validate",
    "windows-installer-preflight",
    "build / generate-sbom",
    "build / generate-bridge / generate_bridge (x86_64-unknown-linux-gnu, ubuntu-22.04, 3.22.3, bridge-artifact)",
    "build / generate-bridge / generate_bridge (x86_64-unknown-linux-gnu, ubuntu-22.04, 3.44.8, bridge-artifact-flutter-3.44)",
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
    "build / Build appimage x86_64-unknown-linux-gnu",
    "build / Build appimage aarch64-unknown-linux-gnu",
    "build / Build flatpak x86_64-unknown-linux-gnu",
    "build / Build flatpak x86_64-unknown-linux-gnu-sciter",
    "build / Build flatpak aarch64-unknown-linux-gnu",
    *ANDROID_JOBS,
}
REQUIRED_STEPS = {
    "build / x86_64-pc-windows-msvc": ("Test Windows MSI coexistence",),
    **{name: ("Sign app APK", "Verify TcDesk APK identity and signer") for name in ANDROID_JOBS},
}
SHA = re.compile(r"[0-9a-f]{40}")
DIGEST = re.compile(r"sha256:[0-9a-f]{64}")
TAG = re.compile(r"v[0-9]+\.[0-9]+\.[0-9]+")
MAX_RELEASE_ASSET_BYTES = 2 * 1024**3 - 1
MAX_ARCHIVE_BYTES = 4 * 1024**3
MAX_ZIP_DIRECTORY_BYTES = 64 * 1024
MAX_PROMOTION_BYTES = 10 * 1024**3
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
        while True:
            response = self.get(f"{path}?per_page=100&page={page}")
            items = response[key] if key else response
            yield from items
            if len(items) < 100:
                return
            page += 1

    def download(self, artifact_id, size, output):
        try:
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
            copy_exact(response, stream, size, f"Artifact {artifact_id} ZIP")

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

    changes = git("diff", "--no-renames", "--name-status", "-z", source_sha, checkout_sha, "--")
    entries = changes.rstrip("\0").split("\0") if changes else []
    for status, path in zip(entries[::2], entries[1::2], strict=True):
        require(status == "A" and path in PROMOTER_FILES, f"Unexpected source change {status} {path!r}")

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


def verify_run(run, run_id, repo_id, workflow_id, source_sha):
    require(
        run.get("id") == run_id
        and run.get("workflow_id") == workflow_id and run.get("path") == BUILD_WORKFLOW
        and (run.get("repository") or {}).get("id") == repo_id
        and (run.get("head_repository") or {}).get("id") == repo_id
        and run.get("head_sha") == source_sha and run.get("event") == "workflow_dispatch",
        "Build run does not match the release workflow, repository, event and source SHA",
    )
    require(run.get("status") == "completed" and run.get("conclusion") == "success",
            "Build run must have completed successfully")
    require(isinstance(run.get("run_attempt"), int) and run["run_attempt"] > 0,
            "Build run has no valid attempt number")
    branch = run.get("head_branch")
    require(isinstance(branch, str) and branch, "Build run has no branch")
    return run["run_attempt"], branch


def verify_jobs(jobs, run_id, attempt, source_sha):
    seen = set()
    for job in jobs:
        name = job["name"]
        require(name in REQUIRED_JOBS | {"stage-release"} and name not in seen,
                f"Unexpected or duplicate job {name!r}")
        seen.add(name)
        conclusion = "skipped" if name == "stage-release" else "success"
        require(
            job.get("run_id") == run_id and job.get("run_attempt") == attempt
            and job.get("head_sha") == source_sha
            and job.get("status") == "completed" and job.get("conclusion") == conclusion,
            f"Job {name!r} must be {conclusion} in build attempt {attempt}",
        )
        for label in REQUIRED_STEPS.get(name, ()):
            steps = [step for step in job.get("steps", []) if step.get("name") == label]
            require(len(steps) == 1 and steps[0].get("status") == "completed"
                    and steps[0].get("conclusion") == "success", f"Job {name!r} must pass {label!r}")
    missing = REQUIRED_JOBS | {"stage-release"}
    require(seen == missing, f"Missing build jobs: {', '.join(sorted(missing - seen))}")


def expected_assets(version):
    prefix = f"tcdesk-{version}"
    assets = {
        "release-sbom": ({"tcdesk.sbom.json"},),
        "release-windows-sciter-x86": ({f"{prefix}-x86-sciter.exe"},),
        "release-ios": ({f"{prefix}-aarch64-unsigned.ipa"},),
        "release-unsigned-desktop": ({f"{prefix}-unsigned.tar.gz"},),
        "release-archlinux": ({f"{prefix}-0-x86_64.pkg.tar.zst"},),
        "release-flatpak-x86_64-sciter": ({f"{prefix}-x86_64-sciter.flatpak"},),
    }
    for arch in ARCHES:
        stem = f"{prefix}-{arch}"
        assets[f"release-windows-{arch}"] = ({f"{stem}.exe", f"{stem}.msi"},)
        assets[f"release-macos-{arch}"] = ({f"{stem}.dmg"}, {f"{stem}-unsigned.dmg"})
        assets[f"release-linux-{arch}"] = ({f"{stem}.deb", f"{prefix}-0.{arch}.rpm", f"{prefix}-0.{arch}-suse.rpm"},)
        assets[f"release-appimage-{arch}"] = ({f"{stem}.AppImage"},)
        assets[f"release-flatpak-{arch}"] = ({f"{stem}.flatpak"},)
    for arch in ("x86_64", "aarch64", "armv7", "universal"):
        assets[f"release-android-{arch}"] = ({f"{prefix}-{arch}-signed.apk"},)
    for arch in ("x86_64", "armv7"):
        assets[f"release-linux-sciter-{arch}"] = ({f"{prefix}-{arch}-sciter.deb"},)
    return assets


def verify_artifacts(artifacts, expected, run_id, repo_id, source_sha, branch, attempt_start):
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
            isinstance(artifact_id, int) and artifact_id > 0 and artifact_id not in ids
            and artifact.get("expired") is False
            and DIGEST.fullmatch(artifact.get("digest") or "")
            and run.get("id") == run_id and run.get("head_sha") == source_sha
            and run.get("head_branch") == branch and run.get("repository_id") == repo_id
            and run.get("head_repository_id") == repo_id,
            f"Artifact {name!r} is expired, lacks a digest, or does not match the release run",
        )
        require(type(size) is int and 0 < size <= MAX_ARCHIVE_BYTES,
                f"Artifact {name!r} has an invalid or oversized ZIP")
        # The artifact API lists the whole run, including artifacts left by older attempts.
        created_at = timestamp(artifact.get("created_at"), name)
        require(attempt_start <= created_at <= datetime.now(timezone.utc),
                f"Artifact {name!r} was not created during the current attempt")
        release_artifacts[name] = artifact
        ids.add(artifact_id)
    require(set(release_artifacts) == set(expected),
            f"Missing release artifacts: {', '.join(sorted(expected.keys() - release_artifacts.keys()))}")
    require(sum(artifact["size_in_bytes"] for artifact in release_artifacts.values()) <= MAX_PROMOTION_BYTES,
            "Release artifact ZIPs exceed the promotion size limit")
    return release_artifacts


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


def prepare_assets(api, artifacts, expected, work):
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
    files = sorted(output.iterdir(), key=lambda path: path.name.encode("ascii"))
    require(len(files) == 28, f"Expected 28 release assets, found {len(files)}")
    hashes = {file.name: sha256(file) for file in files}
    sums = output / "SHA256SUMS"
    sums.write_text("".join(f"{digest}  {name}\n" for name, digest in hashes.items()), encoding="ascii")
    hashes[sums.name] = sha256(sums)
    return {name: (output / name, f"sha256:{digest}") for name, digest in hashes.items()}


def provenance(run_id, attempt, source_sha):
    return f"<!-- tcdesk-release-promoter repo={REPO} run={run_id} attempt={attempt} sha={source_sha} -->"


def draft_notes(marker, run_id, attempt, source_sha):
    return f"""{marker}
TcDesk build from commit `{source_sha}`. [Actions run {run_id}, attempt {attempt}](https://github.com/{REPO}/actions/runs/{run_id}/attempts/{attempt}).

Check the downloaded package against `SHA256SUMS`. Android APKs are signed with the TcDesk release key. Windows EXE and MSI packages are unsigned.

For a macOS DMG with an `-unsigned` suffix, move TcDesk to Applications and approve the app in Privacy & Security if macOS blocks the first launch. Sign the unsigned iOS IPA for your device before installing it.

The release includes the shared offline master password. Anyone with an installer can recover it. [Client release notes](https://github.com/{REPO}/blob/{source_sha}/docs/client-release.md).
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


def stage_draft(api, run_id, attempt, source_sha, tag, files):
    marker = provenance(run_id, attempt, source_sha)
    release_id = find_draft(api, tag, marker)
    tag_sha = check_tag(api, tag, source_sha, missing_ok=True)
    if release_id is not None:
        require(tag_sha is not None, f"Existing draft for {tag} has no tag")
        existing = release_assets(api, release_id, files)
    else:
        existing = set()
        if tag_sha is None:
            api.post("/git/refs", {"ref": f"refs/tags/{tag}", "sha": source_sha})
        check_tag(api, tag, source_sha)
        release = api.post("/releases", {
            "tag_name": tag,
            "target_commitish": source_sha,
            "name": f"TcDesk {tag}",
            "body": draft_notes(marker, run_id, attempt, source_sha),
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

    check_tag(api, tag, source_sha)
    release = api.get(f"/releases/{release_id}")
    require(verify_draft(release, tag, marker) == release_id, "Draft release ID changed")
    require(release_assets(api, release_id, files) == set(files), "Draft release assets are incomplete")
    return release_id


def promote(api, run_id, source_sha, checkout_sha, tag, work):
    repo = api.get("")
    require(repo.get("full_name") == REPO and repo.get("default_branch") == DEFAULT_BRANCH,
            f"Promotion requires the default branch of {REPO}")
    workflow = api.get(f"/actions/workflows/{Path(BUILD_WORKFLOW).name}")
    require(workflow.get("path") == BUILD_WORKFLOW, "Unexpected release build workflow")
    repo_id, workflow_id = repo["id"], workflow["id"]
    run_path = f"/actions/runs/{run_id}"
    run = api.get(run_path)
    attempt, branch = verify_run(run, run_id, repo_id, workflow_id, source_sha)
    attempt_path = f"{run_path}/attempts/{attempt}"
    attempt_run = api.get(attempt_path)
    require(verify_run(attempt_run, run_id, repo_id, workflow_id, source_sha) == (attempt, branch),
            "Build attempt does not match the current run")
    attempt_start = timestamp(attempt_run.get("run_started_at"), "build attempt start")

    require(commit_ref(api, f"heads/{branch}") == source_sha, "Build source branch moved")
    default_sha = commit_ref(api, f"heads/{DEFAULT_BRANCH}")
    version = verify_source(source_sha, checkout_sha, default_sha, tag)
    verify_jobs(api.pages(f"{attempt_path}/jobs", "jobs"), run_id, attempt, source_sha)
    marker = provenance(run_id, attempt, source_sha)
    find_draft(api, tag, marker)
    check_tag(api, tag, source_sha, missing_ok=True)

    expected = expected_assets(version)
    artifacts = verify_artifacts(api.pages(f"{run_path}/artifacts", "artifacts"), expected,
                                 run_id, repo_id, source_sha, branch, attempt_start)
    files = prepare_assets(api, artifacts, expected, work)

    latest = api.get(run_path)
    require(verify_run(latest, run_id, repo_id, workflow_id, source_sha) == (attempt, branch)
            and latest.get("run_started_at") == attempt_run.get("run_started_at"),
            "Build attempt changed during artifact verification")
    require(commit_ref(api, f"heads/{branch}") == source_sha, "Build source branch moved")
    git("merge-base", "--is-ancestor", checkout_sha, commit_ref(api, f"heads/{DEFAULT_BRANCH}"))
    release_id = stage_draft(api, run_id, attempt, source_sha, tag, files)
    print(f"Verified draft release {release_id} for {tag} with {len(files)} assets from build {run_id}/{attempt}.")
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8") as stream:
            stream.write(f"[Draft release](https://github.com/{REPO}/releases/edit/{tag}) ({len(files)} assets)\n\n")
            stream.write(f"Build run {run_id}, attempt {attempt}, commit `{source_sha}`.\n")


def main():
    require(os.environ.get("GITHUB_REPOSITORY") == REPO
            and os.environ.get("GITHUB_REF") == f"refs/heads/{DEFAULT_BRANCH}"
            and os.environ.get("GITHUB_EVENT_NAME") == "workflow_dispatch",
            f"Dispatch promotion from the default branch of {REPO}")
    run_id = os.environ.get("RELEASE_RUN_ID", "")
    source_sha = os.environ.get("RELEASE_SOURCE_SHA", "")
    checkout_sha = os.environ.get("GITHUB_SHA", "")
    tag = os.environ.get("RELEASE_TAG", "")
    token = os.environ.get("GH_TOKEN")
    require(re.fullmatch(r"[1-9][0-9]*", run_id), "Enter a numeric release workflow run ID")
    require(SHA.fullmatch(source_sha) and SHA.fullmatch(checkout_sha), "Enter a full lowercase commit SHA")
    require(TAG.fullmatch(tag), "Enter a release tag in the form vX.Y.Z")
    require(token, "GitHub Actions did not provide the promotion token")
    with tempfile.TemporaryDirectory(prefix="tcdesk-release-", dir=os.environ.get("RUNNER_TEMP")) as work:
        promote(GitHub(token), int(run_id), source_sha, checkout_sha, tag, Path(work))


if __name__ == "__main__":
    try:
        main()
    except (PromotionError, zipfile.BadZipFile, OSError, KeyError, TypeError, ValueError) as error:
        print(f"Promotion failed: {error}", file=sys.stderr)
        sys.exit(1)
