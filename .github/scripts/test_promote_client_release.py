"""Local promotion tests with fake GitHub responses and small ZIP fixtures."""

import base64
import hashlib
from contextlib import chdir
from io import BytesIO
from pathlib import Path
import stat
import subprocess
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch
from urllib.error import HTTPError
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo

import promote_client_release as promoter
import stage_tag_release as tagged


RUN_ID = 170
ATTEMPT = 1
RETRY = 2
SOURCE = "a" * 40
CHECKOUT = "b" * 40
BRANCH = "test/release"
TAG = "v1.5.3"
VERSION = "1.5.3"
START = "2026-01-01T10:00:00Z"
CREATED = "2026-01-01T10:05:00Z"
RETRY_START = "2026-01-01T11:00:00Z"
UNIVERSAL = "release-android-universal"
SBOM = "release-sbom"
APPLE_RETRY = dict(RUN_ID=51087604883, SOURCE="bab5e7020dd0119ef993409bb82b350fdc032798",
                   TAG="v1.5.11", VERSION="1.5.11")
# Public test vector 1 from RFC 8032 section 7.1.
TEST_SEED = bytes.fromhex("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60")
TEST_PUBLIC = bytes.fromhex("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a")


def zip_bytes(files, contents=b"fixture data"):
    buffer = BytesIO()
    with ZipFile(buffer, "w", compression=ZIP_DEFLATED) as archive:
        for file in files:
            archive.writestr(file, contents)
    return buffer.getvalue()


def apple_retry_payloads():
    # Keep the pinned build fixture independent of the promoter's current inventory.
    files = {
        SBOM: ["tcdesk.sbom.json"],
        "release-windows-sciter-x86": ["tcdesk-1.5.11-x86-sciter.exe"],
        "release-ios": ["tcdesk-1.5.11-aarch64-unsigned.ipa"],
        "release-unsigned-desktop": ["tcdesk-1.5.11-unsigned.tar.gz"],
        "release-archlinux": ["tcdesk-1.5.11-0-x86_64.pkg.tar.zst"],
        "release-flatpak-x86_64-sciter": ["tcdesk-1.5.11-x86_64-sciter.flatpak"],
        "release-linux-sciter-x86_64": ["tcdesk-1.5.11-x86_64-sciter.deb"],
        "release-linux-sciter-armv7": ["tcdesk-1.5.11-armv7-sciter.deb"],
    }
    for arch in ("x86_64", "aarch64"):
        files[f"release-windows-{arch}"] = [
            f"tcdesk-1.5.11-{arch}.exe", f"tcdesk-1.5.11-{arch}.msi", f"rustdesk-cli-1.5.11-windows-{arch}.exe"]
        files[f"release-macos-{arch}"] = [f"tcdesk-1.5.11-{arch}.dmg", f"rustdesk-cli-1.5.11-macos-{arch}.zip"]
        files[f"release-linux-{arch}"] = [
            f"tcdesk-1.5.11-{arch}.deb", f"tcdesk-1.5.11-0.{arch}.rpm", f"tcdesk-1.5.11-0.{arch}-suse.rpm",
            f"rustdesk-cli-1.5.11-linux-{arch}.tar.gz"]
        files[f"release-appimage-{arch}"] = [f"tcdesk-1.5.11-{arch}.AppImage"]
        files[f"release-flatpak-{arch}"] = [f"tcdesk-1.5.11-{arch}.flatpak"]
    for arch in ("x86_64", "aarch64", "armv7", "universal"):
        files[f"release-android-{arch}"] = [f"tcdesk-1.5.11-{arch}-signed.apk"]
    return files


class LogStream(BytesIO):
    def getheader(self, name):
        assert name == "Content-Length"
        return str(len(self.getvalue()))


class FakeGitHub:
    def __init__(self, *, apple_retry=False):
        self.run = {
            "id": RUN_ID, "repository": {"id": 10}, "head_repository": {"id": 10},
            "workflow_id": 20, "path": promoter.BUILD_WORKFLOW, "head_sha": SOURCE,
            "head_branch": BRANCH, "event": "workflow_dispatch", "run_attempt": ATTEMPT,
            "status": "completed", "conclusion": "success", "run_started_at": START,
        }
        self.jobs = []
        for job_id, name in enumerate(sorted(promoter.REQUIRED_JOBS | {"stage-release"}), 100):
            if apple_retry and name == "build / build tcdesk-cli linux i686-unknown-linux-gnu":
                continue
            wrappers = [wrapper for wrapper, job in promoter.WRAPPER_PRODUCERS.items() if job == name]
            steps = [{"name": label, "status": "completed", "conclusion": "success", "number": n}
                     for n, label in enumerate(promoter.REQUIRED_STEPS.get(name, ()), 1)]
            label = "Upload deb" if wrappers and wrappers[0].startswith("release-linux-sciter-") else "Upload release assets"
            for offset in range(len(wrappers)):
                steps.append({"name": label, "status": "completed", "conclusion": "success",
                              "number": len(steps) + 1, "started_at": f"2026-01-01T10:04:{56 + 2 * offset}Z",
                              "completed_at": f"2026-01-01T10:04:{57 + 2 * offset}Z"})
            if name in promoter.ANDROID_JOBS:
                steps.append({"name": label, "status": "completed", "conclusion": "skipped", "number": len(steps) + 2})
            self.jobs.append({
                "id": job_id, "name": name, "run_id": RUN_ID, "run_attempt": ATTEMPT,
                "head_sha": SOURCE, "head_branch": BRANCH,
                "status": "completed", "conclusion": "skipped" if name == "stage-release" else "success",
                "started_at": START, "completed_at": "2026-01-01T10:09:00Z", "steps": steps,
                "runner_id": None if name == "stage-release" else job_id + 3000,
                "runner_name": None if name == "stage-release" else f"runner-{job_id}",
                "runner_group_id": 0, "runner_group_name": None, "labels": ["fixture"],
            })
        self.attempts = {ATTEMPT: self.run}
        self.rosters = {ATTEMPT: self.jobs}
        self.artifacts = []
        self.archives = {}
        payloads = apple_retry_payloads() if apple_retry else {
            name: variants[-1] for name, variants in promoter.expected_assets(VERSION).items()}
        for index, (name, files) in enumerate(payloads.items(), 1):
            self.artifacts.append({
                "name": name, "id": index, "expired": False, "created_at": CREATED,
                "workflow_run": {"id": RUN_ID, "head_branch": BRANCH, "head_sha": SOURCE,
                                 "repository_id": 10, "head_repository_id": 10},
            })
            self.set_archive(name, zip_bytes(sorted(files)))
        self.artifacts.append({"name": "bridge-artifact"})
        self.tag = None
        self.release = None
        self.other_releases = []
        self.list_draft = True
        self.assets = {}
        self.next_asset_id = 1
        self.uploaded = {}
        self.mutations = []
        self.interrupt_after = None
        self.logs = {}
        self.log_calls = []
        self.branch_sha = SOURCE
        self.default_sha = CHECKOUT

    def retry_universal(self):
        self.run["conclusion"] = "failure"
        self.run = self.run | {"run_attempt": RETRY, "run_started_at": RETRY_START, "conclusion": "success"}
        self.attempts[RETRY] = self.run
        previous = self.producer(UNIVERSAL)
        changed = self.rerun(previous)
        previous["conclusion"] = "failure"
        self.rosters[RETRY] = [changed]
        artifact = self.artifact(UNIVERSAL)
        old_id = artifact["id"]
        artifact["id"] += 1000
        artifact["created_at"] = artifact["created_at"].replace("T10:", "T11:")
        self.archives[artifact["id"]] = self.archives.pop(old_id)
        for name in self.artifacts:
            wrapper = name["name"]
            if wrapper in promoter.WRAPPER_PRODUCERS:
                job = self.producer(wrapper, RETRY if wrapper == UNIVERSAL else ATTEMPT)
                self.logs[job["id"]] = self.upload_log(job)

    def rerun(self, job):
        steps = [step | {field: step[field].replace("T10:", "T11:")
                         for field in ("started_at", "completed_at") if field in step} for step in job["steps"]]
        return job | {"id": job["id"] + 1000, "run_attempt": RETRY, "started_at": RETRY_START,
                      "completed_at": "2026-01-01T11:09:00Z", "steps": steps}

    def retain_jobs_with_new_ids(self):
        for job in self.jobs:
            if job["name"] == promoter.WRAPPER_PRODUCERS[UNIVERSAL]:
                continue
            new = job | {"id": job["id"] + 1000, "run_attempt": RETRY, "runner_group_id": None}
            if job["name"] == "stage-release":
                new.update(started_at=RETRY_START, completed_at="2026-01-01T10:59:59Z")
            self.rosters[RETRY].append(new)

    def producer(self, wrapper, attempt=ATTEMPT):
        return next(job for job in self.rosters[attempt] if job["name"] == promoter.WRAPPER_PRODUCERS[wrapper])

    def upload_log(self, job):
        wrappers = sorted((name for name, producer in promoter.WRAPPER_PRODUCERS.items() if producer == job["name"]),
                          key=lambda name: (name == "release-archlinux", name))
        uploads = [step for step in job["steps"] if step["name"] in ("Upload deb", "Upload release assets")
                   and step["conclusion"] == "success"]
        lines = []
        for name, step in zip(wrappers, uploads, strict=True):
            start = step["started_at"].replace("Z", ".1111111Z")
            end = step["completed_at"].replace("Z", ".9999999Z")
            artifact = self.artifact(name)
            lines.extend((f"{start} ##[group]Run {promoter.UPLOAD_ACTION}",
                          f"{start} with:", f"{start}   name: {name}", f"{start} ##[endgroup]",
                          f"{end} Artifact {name} has been successfully uploaded! Final size is "
                          f"{artifact['size_in_bytes']} bytes. Artifact ID is {artifact['id']}"))
        return ("\ufeff" + "\r\n".join(lines) + "\r\n").encode("utf-8")

    def artifact(self, name):
        return next(artifact for artifact in self.artifacts if artifact["name"] == name)

    def set_archive(self, name, contents):
        artifact = self.artifact(name)
        artifact["digest"] = f"sha256:{hashlib.sha256(contents).hexdigest()}"
        artifact["size_in_bytes"] = len(contents)
        self.archives[artifact["id"]] = contents

    def get(self, path, *, missing_ok=False):
        if not path:
            return {"full_name": promoter.REPO, "default_branch": "master", "id": 10}
        if path == "/actions/workflows/flutter-tag.yml":
            return {"id": 20, "path": promoter.BUILD_WORKFLOW}
        if path == f"/actions/runs/{RUN_ID}":
            return self.run
        if path.startswith(f"/actions/runs/{RUN_ID}/attempts/"):
            attempt, _, query = path.removeprefix(f"/actions/runs/{RUN_ID}/attempts/").partition("/")
            if query.startswith("jobs?per_page=100&page="):
                jobs = self.rosters[int(attempt)]
                return self.page(jobs, query, "jobs")
            if int(attempt) not in self.attempts:
                raise promoter.PromotionError(f"GET {path} failed with HTTP 404")
            return self.attempts[int(attempt)]
        if path.startswith(f"/actions/runs/{RUN_ID}/artifacts?per_page=100&page="):
            return self.page(self.artifacts, path, "artifacts")
        if path.startswith("/releases?per_page=100&page="):
            start = (int(path.rsplit("=", 1)[1]) - 1) * 100
            releases = self.other_releases + ([self.release] if self.release and self.list_draft else [])
            return releases[start:start + 100]
        if path == "/releases/100":
            return self.release
        if path == f"/releases/tags/{TAG}":
            if self.release and self.release["draft"] is False:
                return self.release
            if missing_ok:
                return None
            raise promoter.PromotionError(f"GET {path} failed with HTTP 404")
        refs = {f"heads/{BRANCH}": self.branch_sha, "heads/master": self.default_sha, f"tags/{TAG}": self.tag}
        if path.startswith("/git/ref/"):
            ref = path.removeprefix("/git/ref/")
            if refs[ref] is None and missing_ok:
                return None
            assert refs[ref] is not None, f"Missing fake ref {ref}"
            return {"ref": f"refs/{ref}", "object": {"type": "commit", "sha": refs[ref]}}
        raise AssertionError(path)

    def page(self, items, query, key):
        start = (int(query.rsplit("=", 1)[1]) - 1) * 100
        return {"total_count": len(items), key: items[start:start + 100]}

    def pages(self, path, key=None):
        if path in ("/releases/100/assets", "/releases/493362601/assets"):
            return iter(self.assets.values())
        return promoter.GitHub.pages(self, path, key)

    def job_log(self, job_id):
        self.log_calls.append(job_id)
        if job_id not in self.logs:
            raise promoter.PromotionError(f"Job {job_id} log request failed with HTTP 404")
        return LogStream(self.logs[job_id])

    def download(self, artifact_id, size, output):
        with output.open("xb") as target:
            promoter.copy_exact(BytesIO(self.archives[artifact_id]), target, size, "Fixture ZIP")

    def post(self, path, values):
        self.mutations.append(path)
        if path == "/git/refs":
            assert self.tag is None and values["ref"] == f"refs/tags/{TAG}"
            self.tag = values["sha"]
            return {}
        if path == "/releases":
            assert self.tag == SOURCE and self.release is None and values["draft"] is True
            self.release = {**values, "id": 100}
            return self.release
        raise AssertionError(path)

    def patch(self, path, values):
        self.mutations.append(f"PATCH:{path}")
        assert path == "/releases/100" and self.release is not None
        updated = {**self.release, **values}
        # Mirror GitHub's REST API quirk: patching a draft without tag_name clears it to untagged-*.
        if self.release["draft"] and "tag_name" not in values:
            updated["tag_name"] = "untagged-deadbeef"
        self.release = updated
        return self.release

    def delete(self, path):
        self.mutations.append(f"DELETE:{path}")
        assert path.startswith("/releases/assets/")
        asset_id = int(path.removeprefix("/releases/assets/"))
        name = next(name for name, asset in self.assets.items() if asset["id"] == asset_id)
        del self.assets[name]
        self.uploaded.pop(name, None)
        return None

    def upload(self, release_id, file):
        assert release_id == 100 and self.release is not None and file.name not in self.assets
        if self.interrupt_after is not None and len(self.assets) == self.interrupt_after:
            raise promoter.PromotionError("Upload interrupted")
        self.mutations.append(file.name)
        self.uploaded[file.name] = file.read_bytes()
        asset = {"id": self.next_asset_id, "name": file.name, "state": "uploaded",
                 "size": file.stat().st_size, "digest": f"sha256:{promoter.sha256(file)}"}
        self.next_asset_id += 1
        self.assets[file.name] = asset
        return asset


class PromotionTests(unittest.TestCase):
    def setUp(self):
        self.key = promoter.Ed25519PrivateKey.from_private_bytes(TEST_SEED)

    def promote(self, api, *, defer_apple=False, stage_ios_completion=False):
        with TemporaryDirectory() as work, patch.object(promoter, "verify_source", return_value=VERSION), \
                patch.object(promoter, "git"), patch.dict(promoter.os.environ, {"GITHUB_STEP_SUMMARY": ""}), \
                patch("builtins.print"):
            promoter.promote(api, RUN_ID, SOURCE, CHECKOUT, TAG, Path(work), self.key,
                             defer_apple=defer_apple, stage_ios_completion=stage_ios_completion)

    def assert_signed(self, api, count=47):
        sums = api.uploaded["SHA256SUMS"]
        signature = api.uploaded["SHA256SUMS.sig"]
        self.assertEqual(len(api.assets), count)
        self.assertEqual(sums, b"".join(
            f"{hashlib.sha256(content).hexdigest()}  {name}\n".encode("ascii")
            for name, content in sorted(api.uploaded.items()) if name not in ("SHA256SUMS", "SHA256SUMS.sig")
        ))
        expected = self.key.sign(b"TcDesk release checksums v1\norg.tonycloud.tcdesk\ntony-cloud/rustdesk\n"
                                 + TAG.encode() + b"\n" + sums)
        self.assertEqual(signature, base64.b64encode(expected) + b"\n")

    def test_signing_requires_the_matching_seed_and_pin(self):
        seed = base64.b64encode(TEST_SEED).decode("ascii")
        with TemporaryDirectory() as work, patch.object(promoter, "SIGNING_PIN", Path(work) / "public"), \
                patch.dict(promoter.os.environ, {}, clear=True):
            def load(encoded):
                promoter.os.environ["TCDESK_RELEASE_ED25519_SEED_BASE64"] = encoded
                return promoter.release_key()

            with self.assertRaises(FileNotFoundError):
                load(seed)
            promoter.SIGNING_PIN.write_bytes(base64.b64encode(TEST_PUBLIC) + b"\n")
            for value in ("", "!", seed[:-4], base64.b64encode(bytes(32)).decode("ascii")):
                with self.assertRaises(promoter.PromotionError):
                    load(value)
            self.assertEqual(load(seed).sign(b"message"), self.key.sign(b"message"))
            promoter.SIGNING_PIN.write_bytes(base64.b64encode(TEST_PUBLIC) + b"\r\n")
            self.assertEqual(load(seed).sign(b"message"), self.key.sign(b"message"))

    def test_tag_draft_resumes_missing_signature_and_rejects_conflicting_signature(self):
        api = FakeGitHub()
        api.tag = SOURCE

        def stage():
            with TemporaryDirectory() as work, patch.object(tagged, "git", return_value=(
                f"{CHECKOUT}\trefs/tags/{TAG}\n{SOURCE}\trefs/tags/{TAG}^{{}}\n"
            )):
                for name, variants in promoter.expected_assets(VERSION).items():
                    wrapper = Path(work) / name
                    wrapper.mkdir()
                    for file in variants[0]:
                        (wrapper / file).write_bytes(b"tag payload")
                tagged.stage_tag(api, RUN_ID, SOURCE, TAG, Path(work), self.key, publish=True)

        api.interrupt_after = 46
        with self.assertRaisesRegex(promoter.PromotionError, "Upload interrupted"):
            stage()
        self.assertTrue(api.release["draft"])
        api.interrupt_after = None
        api.mutations.clear()
        stage()
        self.assertEqual(api.mutations, ["SHA256SUMS.sig", "PATCH:/releases/100"])
        self.assertFalse(api.release["draft"])
        self.assertEqual(api.release["tag_name"], TAG)
        self.assert_signed(api)
        api.assets["SHA256SUMS.sig"]["digest"] = "sha256:" + "0" * 64
        api.mutations.clear()
        with self.assertRaisesRegex(promoter.PromotionError, "different size, digest or state"):
            stage()
        self.assertEqual(api.mutations, [])

    def test_manual_tag_staging_never_publishes_or_modifies_a_published_release(self):
        api = FakeGitHub()
        api.tag = SOURCE
        with TemporaryDirectory() as work, patch.dict(tagged.os.environ, {
            "GITHUB_REF_NAME": TAG, "GITHUB_REF": f"refs/tags/{TAG}", "GITHUB_RUN_ID": str(RUN_ID),
            "GITHUB_REPOSITORY": promoter.REPO, "GITHUB_EVENT_NAME": "workflow_dispatch", "GH_TOKEN": "fixture",
            "RELEASE_COMMIT": SOURCE, "RELEASE_VERSION": VERSION, "RUNNER_TEMP": work,
        }), patch.object(tagged, "GitHub", return_value=api), patch.object(tagged, "release_key", return_value=self.key), \
                patch.object(tagged, "git", side_effect=lambda cmd, *_: SOURCE if cmd == "rev-parse"
                             else f"{SOURCE}\trefs/tags/{TAG}\n"), patch("builtins.print") as log:
            downloads = Path(work) / "tcdesk-payloads"
            for name, variants in promoter.expected_assets(VERSION).items():
                wrapper = downloads / name
                wrapper.mkdir(parents=True)
                for file in variants[0]:
                    (wrapper / file).write_bytes(b"tag payload")
            tagged.main()
            self.assertTrue(api.release["draft"])
            self.assert_signed(api)
            log.assert_called_with(f"Verified draft release 100 for {TAG} from build {RUN_ID}.")
            for name in tagged.CHECKSUM_FILES:
                (downloads / name).unlink()
            with patch.dict(tagged.os.environ, {"GITHUB_EVENT_NAME": "push"}):
                tagged.main()
            self.assertFalse(api.release["draft"])
            log.assert_called_with(f"Verified published release 100 for {TAG} from build {RUN_ID}.")
            for name in tagged.CHECKSUM_FILES:
                (downloads / name).unlink()
            api.mutations.clear()
            (downloads / SBOM / "tcdesk.sbom.json").write_bytes(b"rebuilt payload")
            with self.assertRaisesRegex(promoter.PromotionError, "published release"):
                tagged.main()
            for name in tagged.CHECKSUM_FILES:
                (downloads / name).unlink()
            # The release can be published between discovery and the first asset replacement.
            stale = api.release | {"draft": True}
            with patch.object(tagged, "find_tag_release", return_value=(100, stale)), \
                    self.assertRaisesRegex(promoter.PromotionError, "published release"):
                tagged.main()
            self.assertEqual(api.mutations, [])

    def test_tag_partial_staging_ignores_missing_targets_and_regenerates_checksums_on_rerun(self):
        api = FakeGitHub()
        api.tag = SOURCE
        expected = promoter.expected_assets(VERSION)

        def stage(skip):
            with TemporaryDirectory() as work, patch.object(tagged, "git", return_value=(
                f"{CHECKOUT}\trefs/tags/{TAG}\n{SOURCE}\trefs/tags/{TAG}^{{}}\n"
            )):
                for name, variants in expected.items():
                    if name in skip:
                        continue
                    wrapper = Path(work) / name
                    wrapper.mkdir()
                    for file in variants[0]:
                        (wrapper / file).write_bytes(f"payload:{file}".encode("ascii"))
                tagged.stage_tag(api, RUN_ID, SOURCE, TAG, Path(work), self.key, publish=True)

        # Initial tag build succeeds without both macOS targets -> stays a draft.
        stage({"release-macos-x86_64", "release-macos-aarch64"})
        self.assertTrue(api.release["draft"])
        self.assertEqual(api.release["tag_name"], TAG)
        self.assertEqual(len(api.assets), promoter.EXPECTED_PAYLOAD_COUNT - 4 + 2)
        self.assertIn("`release-macos-aarch64`, `release-macos-x86_64`", api.release["body"])
        self.assert_signed(api, count=promoter.EXPECTED_PAYLOAD_COUNT - 4 + 2)
        first_sums = api.uploaded["SHA256SUMS"]
        first_sig = api.uploaded["SHA256SUMS.sig"]

        # Rerun adds macOS ARM64 while draft is still partial; preserves tag_name and regenerates checksums.
        api.mutations.clear()
        stage({"release-macos-x86_64"})
        self.assertTrue(api.release["draft"])
        self.assertEqual(api.release["tag_name"], TAG)
        self.assertEqual(len(api.assets), promoter.EXPECTED_PAYLOAD_COUNT - 2 + 2)
        self.assertNotIn("`release-macos-aarch64`", api.release["body"])
        self.assertIn("`release-macos-x86_64`", api.release["body"])
        self.assertNotEqual(api.uploaded["SHA256SUMS"], first_sums)
        self.assertNotEqual(api.uploaded["SHA256SUMS.sig"], first_sig)
        self.assert_signed(api, count=promoter.EXPECTED_PAYLOAD_COUNT - 2 + 2)
        self.assertIn("SHA256SUMS", api.mutations)
        self.assertIn("SHA256SUMS.sig", api.mutations)

        # Even if GitHub marked the draft untagged-*, a rerun completing all targets reuses and publishes it.
        api.release["tag_name"] = "untagged-c0674ce9e66e13cd06e8"
        api.mutations.clear()
        stage(set())
        self.assertFalse(api.release["draft"])
        self.assertEqual(api.release["tag_name"], TAG)
        self.assertEqual(len(api.assets), promoter.EXPECTED_PAYLOAD_COUNT + 2)
        self.assertNotIn("Unavailable targets", api.release["body"])
        self.assert_signed(api, count=promoter.EXPECTED_PAYLOAD_COUNT + 2)
        self.assertNotIn("/releases", api.mutations)

        # A new workflow run on the same commit reuses the same release and replaces only changed assets.
        rebuilt_file = f"tcdesk-{VERSION}-x86_64.exe"
        api.mutations.clear()
        with TemporaryDirectory() as work, patch.object(tagged, "git", return_value=(
            f"{CHECKOUT}\trefs/tags/{TAG}\n{SOURCE}\trefs/tags/{TAG}^{{}}\n"
        )):
            for name, variants in expected.items():
                wrapper = Path(work) / name
                wrapper.mkdir()
                for file in variants[0]:
                    body = b"rebuilt payload" if file == rebuilt_file else f"payload:{file}".encode("ascii")
                    (wrapper / file).write_bytes(body)
            tagged.stage_tag(api, RUN_ID + 1, SOURCE, TAG, Path(work), self.key, publish=True)
        self.assertNotIn("/releases", api.mutations)
        self.assertIn(rebuilt_file, api.mutations)
        self.assertEqual(api.uploaded[rebuilt_file], b"rebuilt payload")
        self.assertIn("SHA256SUMS", api.mutations)
        self.assertIn("SHA256SUMS.sig", api.mutations)
        self.assertIn(f"run={RUN_ID + 1} sha={SOURCE}", api.release["body"])
        self.assert_signed(api, count=promoter.EXPECTED_PAYLOAD_COUNT + 2)
        # Unchanged assets were not reuploaded.
        self.assertNotIn("tcdesk.sbom.json", api.mutations)

        # A build from a different commit SHA for the same tag is still rejected.
        other_sha = "c" * 40
        api.tag = other_sha
        api.mutations.clear()
        with TemporaryDirectory() as work, patch.object(tagged, "git", return_value=(
            f"{other_sha}\trefs/tags/{TAG}\n"
        )):
            wrapper = Path(work) / SBOM
            wrapper.mkdir()
            (wrapper / "tcdesk.sbom.json").write_bytes(b"other commit")
            with self.assertRaisesRegex(promoter.PromotionError, "without this tag build's provenance"):
                tagged.stage_tag(api, RUN_ID + 2, other_sha, TAG, Path(work), self.key)
        self.assertEqual(api.mutations, [])

    def test_tag_partial_staging_rejects_empty_or_unexpected_wrappers(self):
        api = FakeGitHub()
        api.tag = SOURCE
        with TemporaryDirectory() as work, patch.object(tagged, "git", return_value=(
            f"{CHECKOUT}\trefs/tags/{TAG}\n{SOURCE}\trefs/tags/{TAG}^{{}}\n"
        )):
            with self.assertRaisesRegex(promoter.PromotionError, "No release artifacts were produced"):
                tagged.stage_tag(api, RUN_ID, SOURCE, TAG, Path(work), self.key)
            unexpected = Path(work) / "release-unknown"
            unexpected.mkdir()
            (unexpected / "foo.bin").write_bytes(b"x")
            with self.assertRaisesRegex(promoter.PromotionError, "Unexpected release artifacts"):
                tagged.stage_tag(api, RUN_ID, SOURCE, TAG, Path(work), self.key)
        self.assertEqual(api.mutations, [])

    def reject(self, api, message):
        with self.assertRaisesRegex(promoter.PromotionError, message):
            self.promote(api)
        self.assertEqual(api.mutations, [])

    def test_wrong_source_failed_build_and_skipped_step_rejected(self):
        for fault in ("wrong SHA", "failed run", "skipped signing"):
            with self.subTest(fault=fault):
                api = FakeGitHub()
                if fault == "wrong SHA":
                    api.run["head_sha"] = CHECKOUT
                elif fault == "failed run":
                    api.run["conclusion"] = "failure"
                else:
                    signing_job = next(job for job in api.jobs if job["name"] == promoter.ANDROID_JOBS[0])
                    signing_job["steps"][0]["conclusion"] = "skipped"
                with self.assertRaises(promoter.PromotionError):
                    self.promote(api)
                self.assertEqual(api.mutations, [])

    def test_bad_artifact_metadata_and_zip_contents_rejected(self):
        for fault in ("expired", "prior attempt", "missing digest", "mismatched digest", "extra wrapper",
                      "extra file", "traversal", "symlink"):
            with self.subTest(fault=fault):
                api = FakeGitHub()
                name = "release-sbom"
                artifact = api.artifact(name)
                if fault == "expired":
                    artifact["expired"] = True
                elif fault == "prior attempt":
                    artifact["created_at"] = "2026-01-01T09:59:00Z"
                elif fault == "missing digest":
                    del artifact["digest"]
                elif fault == "mismatched digest":
                    artifact["digest"] = "sha256:" + "7" * 64
                elif fault == "extra wrapper":
                    api.artifacts.append({"name": "release-unknown"})
                elif fault == "extra file":
                    api.set_archive(name, zip_bytes(["tcdesk.sbom.json", "extra.exe"]))
                elif fault == "traversal":
                    api.set_archive(name, zip_bytes(["../tcdesk.sbom.json"]))
                else:
                    link = ZipInfo("tcdesk.sbom.json")
                    link.create_system = 3
                    link.external_attr = (stat.S_IFLNK | 0o777) << 16
                    api.set_archive(name, zip_bytes([link]))
                with self.assertRaises(promoter.PromotionError):
                    self.promote(api)
                self.assertEqual(api.mutations, [])

    def test_raw_archive_stream_must_match_declared_size(self):
        for change, error in ((1, "ended before"), (-1, "exceeds")):
            with self.subTest(size_change=change):
                api = FakeGitHub()
                api.artifact("release-sbom")["size_in_bytes"] += change
                with self.assertRaisesRegex(promoter.PromotionError, error):
                    self.promote(api)
                self.assertEqual(api.mutations, [])

    def test_small_zip_cannot_expand_beyond_release_limits(self):
        for limit, error in (("MAX_RELEASE_ASSET_BYTES", "oversized uncompressed size"),
                             ("MAX_PROMOTION_BYTES", "Extracted release assets exceed")):
            with self.subTest(limit=limit):
                api = FakeGitHub()
                archive = zip_bytes(["tcdesk.sbom.json"], b"\0" * 32768)
                self.assertLess(len(archive), 1024)
                api.set_archive("release-sbom", archive)
                with patch.object(promoter, limit, 8192), self.assertRaisesRegex(promoter.PromotionError, error):
                    self.promote(api)
                self.assertEqual(api.mutations, [])

    def test_oversized_zip_directory_rejected(self):
        api = FakeGitHub()
        member = ZipInfo("tcdesk.sbom.json")
        member.comment = b"a" * 65535
        api.set_archive("release-sbom", zip_bytes([member]))
        with self.assertRaisesRegex(promoter.PromotionError, "oversized ZIP directory"):
            self.promote(api)
        self.assertEqual(api.mutations, [])

    def test_wrong_tag_public_release_and_conflicting_asset_rejected(self):
        for fault, error in (
            ("wrong tag", "already points to"),
            ("published", "already exists without this draft's provenance"),
            ("wrong provenance", "already exists without this draft's provenance"),
            ("duplicate", "Multiple releases already use tag"),
            ("different digest", "different size, digest or state"),
            ("unexpected asset", "Unexpected release asset"),
        ):
            with self.subTest(fault=fault):
                api = FakeGitHub()
                api.tag = CHECKOUT if fault == "wrong tag" else SOURCE
                if fault != "wrong tag":
                    api.release = {"id": 100, "tag_name": TAG, "draft": fault != "published", "prerelease": False,
                                   "body": promoter.provenance(RUN_ID, ATTEMPT, SOURCE)}
                    if fault == "wrong provenance":
                        api.release["body"] = promoter.provenance(RUN_ID, ATTEMPT + 1, SOURCE)
                    if fault == "duplicate":
                        api.other_releases = [{"id": 2, "tag_name": TAG}]
                        api.other_releases.extend({"tag_name": f"v1.0.{index}"} for index in range(99))
                    name = "extra.exe" if fault == "unexpected asset" else "tcdesk.sbom.json"
                    api.assets[name] = {"name": name, "size": 12, "state": "uploaded", "digest": "sha256:" + "1" * 64}
                with self.assertRaisesRegex(promoter.PromotionError, error):
                    self.promote(api)
                self.assertEqual(api.mutations, [])

    def test_partial_draft_resumes_and_full_draft_is_idempotent(self):
        api = FakeGitHub()
        api.retry_universal()
        api.retain_jobs_with_new_ids()
        api.list_draft = False
        api.interrupt_after = 3
        with self.assertRaisesRegex(promoter.PromotionError, "Upload interrupted"):
            self.promote(api)
        self.assertEqual(api.tag, SOURCE)
        self.assertEqual(len(api.assets), 3)
        self.assertIs(api.release["draft"], True)
        partial = api.assets.copy()

        api.interrupt_after = None
        api.mutations.clear()
        api.list_draft = True
        api.other_releases = [{"tag_name": f"v1.0.{index}"} for index in range(100)]
        api.log_calls.clear()
        self.promote(api)
        self.assertEqual(set(api.log_calls), set(api.logs))
        self.assertEqual(len(api.log_calls), 22)
        self.assert_signed(api)
        self.assertEqual(len(api.mutations), 44)
        self.assertEqual({name: api.assets[name] for name in partial}, partial)
        api.mutations.clear()
        self.promote(api)
        self.assertEqual(api.mutations, [])

    def test_first_attempt_promotes_without_job_logs(self):
        api = FakeGitHub()
        self.promote(api)
        self.assert_signed(api)
        for arch in ("x86_64", "aarch64", "x86"):
            self.assertIn(f"tcdesk-cli-{VERSION}-windows-{arch}.exe", api.assets)
        for arch in ("x86_64", "aarch64", "armv7", "x86"):
            self.assertIn(f"tcdesk-cli-{VERSION}-linux-{arch}.tar.gz", api.assets)
            self.assertIn(f"tcdesk-cli-{VERSION}-linux-{arch}.deb", api.assets)
            self.assertIn(f"tcdesk-host-{VERSION}-linux-{arch}.deb", api.assets)
        for arch in ("x86_64", "aarch64"):
            self.assertIn(f"tcdesk-cli-{VERSION}-macos-{arch}.zip", api.assets)
        self.assertEqual(api.log_calls, [])

    def cancelled_apple(self, wrappers):
        api = FakeGitHub(apple_retry=True)
        api.retry_universal()
        api.run["conclusion"] = "failure"
        for wrapper in wrappers:
            job = api.producer(wrapper)
            label = "macos-latest" if wrapper == "release-ios" else "macos-15-intel"
            job.update(conclusion="cancelled", runner_id=0, runner_name="", runner_group_name="", steps=[], labels=[label])
            api.rosters[RETRY].append(api.rerun(job))
            api.artifacts.remove(api.artifact(wrapper))
        return api

    @patch.multiple(__name__, **APPLE_RETRY)
    def test_only_unstarted_apple_downloads_deferred_from_signed_draft(self):
        ios, intel = "release-ios", "release-macos-x86_64"
        for wrappers in ((ios,), (intel,), (ios, intel)):
            with self.subTest(wrappers=wrappers):
                api = self.cancelled_apple(wrappers)
                self.reject(api, "must have completed successfully")
                self.promote(api, defer_apple=True)
                self.assertTrue(api.release["draft"])
                self.assertEqual(api.tag, SOURCE)
                self.assertIn(promoter.provenance(RUN_ID, RETRY, SOURCE), api.release["body"])
                self.assertIn("download `rustdesk-cli`", api.release["body"])
                self.assertEqual(len(api.log_calls), 21 - len(wrappers))
                self.assert_signed(api, 36 - (ios in wrappers) - 2 * (intel in wrappers))
                for wrapper, files in apple_retry_payloads().items():
                    for name in files:
                        self.assertEqual(name in api.assets, wrapper not in wrappers)
                        if wrapper in wrappers:
                            self.assertIn(name, api.release["body"])
                api.release["draft"] = False
                api.mutations.clear()
                with self.assertRaisesRegex(promoter.PromotionError, "already exists"):
                    self.promote(api, defer_apple=True)
                self.assertEqual(api.mutations, [])

    @patch.multiple(__name__, **APPLE_RETRY)
    def test_apple_deferral_rejects_other_builds_and_unverified_uploads(self):
        for field, value in (("RUN_ID", 123), ("SOURCE", CHECKOUT), ("TAG", "v1.5.12")):
            with self.subTest(field=field), patch(f"{__name__}.{field}", value), \
                    self.assertRaisesRegex(promoter.PromotionError, "restricted to the pinned"):
                self.promote(FakeGitHub(), defer_apple=True)
        job_faults = {"runner_id": 123, "runner_name": "mac", "steps": [{}], "conclusion": "failure"}
        for fault in (*job_faults, "earlier runner", "stage", "other job", "notary", "receipt", "unexpected upload",
                      "no cancellation", "run changed", "new CLI job", "renamed CLI"):
            with self.subTest(fault=fault):
                api = self.cancelled_apple([] if fault == "no cancellation" else ["release-ios"])
                if fault in job_faults:
                    api.producer("release-ios", RETRY)[fault] = job_faults[fault]
                elif fault == "earlier runner":
                    api.producer("release-ios")["runner_id"] = 123
                elif fault == "stage":
                    next(job for job in api.jobs if job["name"] == "stage-release")["conclusion"] = "cancelled"
                elif fault == "other job":
                    api.producer(SBOM)["conclusion"] = "cancelled"
                elif fault == "notary":
                    api.producer("release-macos-x86_64")["steps"][0]["conclusion"] = "skipped"
                elif fault == "receipt":
                    api.logs.clear()
                elif fault == "unexpected upload":
                    api.artifacts.append(FakeGitHub().artifact("release-ios"))
                elif fault == "run changed":
                    api.run = api.run | {"conclusion": "cancelled"}
                elif fault == "new CLI job":
                    api.jobs.append(FakeGitHub().producer("release-linux-cli-x86"))
                elif fault == "renamed CLI":
                    wrapper = "release-macos-x86_64"
                    api.set_archive(wrapper, zip_bytes(["tcdesk-1.5.11-x86_64.dmg", "tcdesk-cli-1.5.11-macos-x86_64.zip"]))
                    job = api.producer(wrapper)
                    api.logs[job["id"]] = api.upload_log(job)
                with self.assertRaises(promoter.PromotionError):
                    self.promote(api, defer_apple=True)
                self.assertEqual(api.mutations, [])

    def completed_ios(self):
        api = self.cancelled_apple(["release-ios"])
        skipped = next(job for job in api.jobs if job["name"] == "stage-release")
        for attempt in (3, 4, 5):
            api.run = api.attempts[attempt] = api.run | {"run_attempt": attempt}
            api.rosters[attempt] = [skipped | {"id": 3000 + attempt, "run_attempt": attempt}]
        self.promote(api, defer_apple=True)
        api.release.update(id=493362601, draft=False, published_at=RETRY_START)
        api.mutations.clear()
        api.log_calls.clear()
        del api.logs[api.producer("release-ios")["id"]]

        fresh = FakeGitHub(apple_retry=True)
        job = api.rerun(fresh.producer("release-ios")) | {"id": 6000, "run_attempt": 6}
        api.run = api.attempts[6] = api.run | {"run_attempt": 6, "conclusion": "success"}
        api.rosters[6] = [job]
        artifact = fresh.artifact("release-ios") | {"created_at": "2026-01-01T11:05:00Z"}
        api.artifacts.append(artifact)
        api.archives[artifact["id"]] = fresh.archives[artifact["id"]]
        api.logs[job["id"]] = api.upload_log(job)
        return api

    @patch.multiple(__name__, **APPLE_RETRY, BRANCH="tonycloud/web-policy-rkmpp-20261201")
    def test_ios_completion_stages_only_ipa_and_full_signed_checksums(self):
        api = self.completed_ios()
        with TemporaryDirectory() as output, patch.dict(promoter.os.environ, {"RUNNER_TEMP": output}):
            self.promote(api, stage_ios_completion=True)
            staged = {file.name: file.read_bytes() for file in (Path(output) / "tcdesk-ios-completion").iterdir()}
        ipa = "tcdesk-1.5.11-aarch64-unsigned.ipa"
        self.assertEqual(set(staged), {ipa, "SHA256SUMS", "SHA256SUMS.sig"})
        self.assertEqual(staged[ipa], b"fixture data")
        self.assertEqual(api.mutations, [])
        self.assertEqual(set(api.log_calls), set(api.logs))
        self.assert_signed(api, 35)
        api.uploaded.update(staged)
        api.assets[ipa] = {}
        self.assert_signed(api, 36)

    @patch.multiple(__name__, **APPLE_RETRY, BRANCH="tonycloud/web-policy-rkmpp-20261201")
    def test_ios_completion_rejects_wrong_build_or_changed_public_release(self):
        for fault in ("deferral", "failed", "checkout", "receipt", "id", "marker", "tag", "missing", "unexpected",
                      "tcdesk.sbom.json", "SHA256SUMS", "SHA256SUMS.sig"):
            with self.subTest(fault=fault), TemporaryDirectory() as output, \
                    patch.dict(promoter.os.environ, {"RUNNER_TEMP": output}):
                api = self.completed_ios()
                if fault == "failed":
                    api.run["conclusion"] = "failure"
                elif fault == "checkout":
                    api.default_sha = "d" * 40
                elif fault == "receipt":
                    del api.logs[6000]
                elif fault == "id":
                    api.release["id"] = 123
                elif fault == "marker":
                    api.release["body"] += promoter.provenance(RUN_ID, 6, SOURCE)
                elif fault == "tag":
                    api.tag = CHECKOUT
                elif fault == "missing":
                    del api.assets["tcdesk.sbom.json"]
                elif fault == "unexpected":
                    api.assets["extra"] = {"name": "extra"}
                elif fault in api.assets:
                    api.assets[fault]["digest"] = "sha256:" + "0" * 64
                with self.assertRaises(promoter.PromotionError):
                    self.promote(api, defer_apple=fault == "deferral", stage_ios_completion=True)
                self.assertEqual(api.mutations, [])
                self.assertEqual(list(Path(output).iterdir()), [])

    def test_missing_cli_rejected_before_draft(self):
        cases = (
            ("release-windows-x86_64", [f"tcdesk-{VERSION}-x86_64.{ext}" for ext in ("exe", "msi")]),
            ("release-macos-x86_64", [f"tcdesk-{VERSION}-x86_64.dmg", f"rustdesk-cli-{VERSION}-macos-x86_64.zip"]),
            ("release-windows-sciter-x86", [f"tcdesk-{VERSION}-x86-sciter.exe"]),
            ("release-linux-sciter-armv7", [f"tcdesk-{VERSION}-armv7-sciter.deb", f"tcdesk-cli-{VERSION}-linux-armv7.tar.gz",
                                            f"tcdesk-host-{VERSION}-linux-armv7.deb"]),
            ("release-linux-cli-x86", [f"tcdesk-cli-{VERSION}-linux-x86.tar.gz", f"tcdesk-host-{VERSION}-linux-x86.deb"]),
        )
        for wrapper, files in cases:
            with self.subTest(wrapper=wrapper):
                api = FakeGitHub()
                api.set_archive(wrapper, zip_bytes(files))
                self.reject(api, "missing, unexpected or duplicate ZIP entries")

    def test_missing_linux_host_deb_rejected_before_draft(self):
        for arch, wrapper in (("x86_64", "release-linux-x86_64"), ("aarch64", "release-linux-aarch64"),
                              ("armv7", "release-linux-sciter-armv7"), ("x86", "release-linux-cli-x86")):
            with self.subTest(wrapper=wrapper):
                files = [f"tcdesk-cli-{VERSION}-linux-{arch}.tar.gz", f"tcdesk-cli-{VERSION}-linux-{arch}.deb"]
                if arch in ("x86_64", "aarch64"):
                    files.extend([f"tcdesk-{VERSION}-{arch}.deb", f"tcdesk-{VERSION}-0.{arch}.rpm",
                                  f"tcdesk-{VERSION}-0.{arch}-suse.rpm"])
                elif arch == "armv7":
                    files.append(f"tcdesk-{VERSION}-armv7-sciter.deb")
                api = FakeGitHub()
                api.set_archive(wrapper, zip_bytes(files))
                self.reject(api, "missing, unexpected or duplicate ZIP entries")

    def test_macos_requires_notarization_before_upload(self):
        for arch in ("x86_64", "aarch64"):
            for fault in ("skipped", "late"):
                with self.subTest(arch=arch, fault=fault):
                    api = FakeGitHub()
                    steps = api.producer(f"release-macos-{arch}")["steps"]
                    notary = next(s for s in steps if s["name"] == "Notarize and verify macOS releases")
                    if fault == "skipped":
                        notary["conclusion"] = "skipped"
                        self.reject(api, "must pass 'Notarize")
                    else:
                        notary["number"] = steps[-1]["number"] + 1
                        self.reject(api, "must notarize macOS downloads before upload")

    def test_unsigned_macos_downloads_rejected(self):
        api = FakeGitHub()
        api.set_archive("release-macos-aarch64", zip_bytes([
            f"tcdesk-{VERSION}-aarch64-unsigned.dmg", f"tcdesk-cli-{VERSION}-macos-aarch64-unsigned.zip",
        ]))
        self.reject(api, "missing, unexpected or duplicate ZIP entries")

    def test_upstream_riscv_job_must_be_skipped_if_listed(self):
        for change in ({}, {"conclusion": "success"}, {"runner_id": 123}, {"steps": [{"name": "Publish"}]}):
            with self.subTest(change=change):
                api = FakeGitHub()
                skipped = next(job for job in api.jobs if job["name"] == "stage-release")
                api.jobs.append(skipped | {"id": 999, "name": "build / build rustdesk linux riscv64"} | change)
                if change:
                    self.reject(api, "RISC-V job must be skipped")
                else:
                    self.promote(api)

    def test_skipped_flatpak_matrix_requires_all_later_producers(self):
        api = FakeGitHub()
        skipped = next(job for job in api.jobs if job["name"] == "stage-release")
        matrix = skipped | {"id": 999, "name": "build / Build flatpak ${{ matrix.job.target }}${{ matrix.job.suffix }}"}
        flatpaks = [job for job in api.jobs if job["name"].startswith("build / Build flatpak ")]
        api.attempts[1] = api.run | {"conclusion": "failure", "run_started_at": "2026-01-01T09:00:00Z"}
        api.attempts[2] = api.run | {"conclusion": "failure", "run_attempt": 2}
        api.attempts[3] = api.run | {"run_attempt": 3, "run_started_at": RETRY_START}
        api.rosters[1] = [job for job in api.jobs if job not in flatpaks] + [matrix]
        api.rosters[2] = [matrix | {"id": 998, "run_attempt": 2}]
        api.rosters[3] = [api.rerun(job) | {"run_attempt": 3} for job in flatpaks]
        args = (api, RUN_ID, 3, 10, 20, SOURCE, BRANCH)
        _, selected, _ = promoter.verify_job_history(*args)
        self.assertEqual(set(selected), promoter.REQUIRED_JOBS | {"stage-release"})
        api.rosters[3].pop()
        with self.assertRaisesRegex(promoter.PromotionError, "Missing build jobs"):
            promoter.verify_job_history(*args)
        api.rosters[1].append(flatpaks[-1])
        with self.assertRaisesRegex(promoter.PromotionError, "must run after"):
            promoter.verify_job_history(*args)

    def test_invalid_flatpak_matrix_rejected(self):
        for change in ({"runner_id": 1}, {"runner_name": "host"}, {"steps": [{}]},
                       {"conclusion": "success"}, {"run_attempt": RETRY}, {}):
            with self.subTest(change=change):
                api = FakeGitHub()
                api.retry_universal()
                skipped = next(job for job in api.jobs if job["name"] == "stage-release")
                matrix = skipped | {"id": 999, "name": promoter.FLATPAK_MATRIX} | change
                api.rosters[matrix["run_attempt"]].append(matrix)
                if not change:
                    api.jobs.append(matrix | {"id": 998})
                self.reject(api, "Invalid skipped Flatpak matrix" if change else "Duplicate execution")

    def test_retry_accepts_exact_prior_job_echoes(self):
        api = FakeGitHub()
        api.retry_universal()
        api.rosters[RETRY].extend(api.jobs)
        self.promote(api)
        self.assert_signed(api)

    def test_latest_execution_overrides_retained_success(self):
        for conclusion in ("failure", "skipped", "success"):
            with self.subTest(conclusion=conclusion):
                api = FakeGitHub()
                api.retry_universal()
                old = api.producer(SBOM)
                new = api.rerun(old) | {"conclusion": conclusion}
                api.rosters[RETRY].append(new)
                if conclusion == "success":
                    self.reject(api, "was not created during job")
                else:
                    self.reject(api, "must be success in its latest execution")

    def test_retry_rejects_inconsistent_copied_jobs(self):
        for field, value in (("started_at", "2026-01-01T10:00:01Z"), ("completed_at", RETRY_START),
                             ("runner_id", 9890), ("runner_group_id", 18), ("steps", []),
                             ("conclusion", "failure")):
            with self.subTest(field=field):
                api = FakeGitHub()
                api.retry_universal()
                api.retain_jobs_with_new_ids()
                api.producer(SBOM, RETRY)[field] = value
                self.reject(api, "neither ran in attempt 2 nor matches its prior execution")

        api = FakeGitHub()
        api.retry_universal()
        api.retain_jobs_with_new_ids()
        del api.producer(SBOM, RETRY)["started_at"]
        self.reject(api, "Invalid timestamp for job .* start")

        api = FakeGitHub()
        api.retry_universal()
        api.retain_jobs_with_new_ids()
        api.jobs.remove(api.producer(SBOM))
        self.reject(api, "neither ran in attempt 2 nor matches its prior execution")

        api = FakeGitHub()
        api.retry_universal()
        original = api.producer(SBOM)
        api.rosters[RETRY].append(api.rerun(original))
        later = RETRY + 1
        api.run = api.run | {"run_attempt": later, "run_started_at": "2026-01-01T12:00:00Z"}
        api.attempts[later] = api.run
        api.rosters[later] = [original | {"id": original["id"] + 2000, "run_attempt": later}]
        self.reject(api, "neither ran in attempt 3 nor matches its prior execution")

    def test_retry_requires_new_artifact_for_selected_job(self):
        for fault in ("stale", "deleted", "wrong id"):
            with self.subTest(fault=fault):
                api = FakeGitHub()
                api.retry_universal()
                artifact = api.artifact(UNIVERSAL)
                if fault == "stale":
                    artifact["created_at"] = CREATED
                    self.reject(api, "was not created during job")
                elif fault == "deleted":
                    api.artifacts.remove(artifact)
                    self.reject(api, "Missing release artifacts")
                else:
                    artifact["id"] += 1
                    self.reject(api, "does not match job .* and its artifact")

    def test_retry_requires_unambiguous_receipts_from_selected_uploads(self):
        for fault, error in (
            ("wrong job", "misplaced upload receipt"),
            ("wrong attempt", "misplaced upload invocation"),
            ("wrong step", "does not match job .* and its artifact"),
            ("wrong pin", "misplaced upload receipt"),
            ("orphan", "Missing upload receipts"),
            ("duplicate receipt", "Ambiguous or misplaced upload receipt"),
            ("wrong size", "does not match job .* and its artifact"),
            ("duplicate id", "does not match the release run"),
            ("no log", "log request failed with HTTP 404"),
            ("truncated log", "log is truncated"),
        ):
            with self.subTest(fault=fault):
                api = FakeGitHub()
                api.retry_universal()
                job_id = api.producer(UNIVERSAL, RETRY)["id"]
                receipt_log = api.logs[job_id]
                if fault == "wrong job":
                    api.logs[job_id] = api.logs[api.producer(SBOM)["id"]]
                elif fault == "wrong attempt":
                    api.logs[job_id] = receipt_log.replace(b"T11:", b"T10:")
                elif fault == "wrong step":
                    api.logs[job_id] = receipt_log.replace(b"T11:04:57.", b"T11:05:57.")
                elif fault == "wrong pin":
                    api.logs[job_id] = receipt_log.replace(promoter.UPLOAD_ACTION.encode(), b"actions/upload-artifact@other")
                elif fault == "orphan":
                    api.logs[job_id] = b"2026-01-01T11:04:57.123Z Unrelated output\n"
                elif fault == "duplicate receipt":
                    api.logs[job_id] += receipt_log.splitlines(keepends=True)[-1]
                elif fault == "wrong size":
                    size = str(api.artifact(UNIVERSAL)["size_in_bytes"]).encode()
                    api.logs[job_id] = receipt_log.replace(b"size is " + size, b"size is 1")
                elif fault == "duplicate id":
                    api.artifact(UNIVERSAL)["id"] = api.artifact(SBOM)["id"]
                elif fault == "no log":
                    del api.logs[job_id]
                elif fault == "truncated log":
                    api.logs[job_id] = receipt_log.rstrip(b"\r\n")
                self.reject(api, error)

    def test_retry_rejects_incomplete_or_inconsistent_job_history(self):
        for fault, error in (
            ("missing attempt", "failed with HTTP 404"),
            ("incomplete jobs", "Incomplete or inconsistent pages"),
            ("unknown job", "Unexpected or duplicate job"),
            ("duplicate job id", "Unexpected or duplicate job"),
            ("duplicate execution", "Duplicate execution"),
            ("false echo", "Inconsistent prior job"),
            ("wrong branch", "does not match the current run"),
        ):
            with self.subTest(fault=fault):
                api = FakeGitHub()
                api.retry_universal()
                new = api.producer(UNIVERSAL, RETRY)
                if fault == "missing attempt":
                    del api.attempts[ATTEMPT]
                elif fault == "incomplete jobs":
                    jobs_page = api.page
                    with patch.object(api, "page", side_effect=lambda items, query, key:
                                      jobs_page(items, query, key) | {"total_count": 101}):
                        self.reject(api, error)
                    continue
                elif fault == "unknown job":
                    new["name"] = "build / unexpected"
                elif fault == "duplicate job id":
                    api.rosters[RETRY].append(new.copy())
                elif fault == "duplicate execution":
                    api.rosters[RETRY].append(new | {"id": 9588})
                elif fault == "false echo":
                    api.rosters[RETRY].append(api.producer(SBOM) | {"started_at": RETRY_START})
                elif fault == "wrong branch":
                    api.attempts[ATTEMPT]["head_branch"] = "test/other"
                self.reject(api, error)

    def test_verification_rechecks_run_branch_and_release_inventory(self):
        for fault, error in (("attempt", "Build attempt changed"), ("branch", "Build source branch moved"),
                             ("artifact id", "Release artifact inventory changed"),
                             ("artifact digest", "Release artifact inventory changed")):
            with self.subTest(fault=fault):
                api = FakeGitHub()
                api.retry_universal()
                prepare_assets = promoter.prepare_assets

                def change_after_download(*args):
                    files = prepare_assets(*args)
                    if fault == "attempt":
                        api.run = api.run | {"run_attempt": RETRY + 1}
                    elif fault == "branch":
                        api.branch_sha = CHECKOUT
                    elif fault == "artifact id":
                        api.artifact(SBOM)["id"] += 1000
                    else:
                        api.artifact(SBOM)["digest"] = "sha256:" + "4" * 64
                    return files

                with patch.object(promoter, "prepare_assets", side_effect=change_after_download):
                    self.reject(api, error)

    def test_retry_starting_during_final_artifact_list_blocks_staging(self):
        api = FakeGitHub()
        api.retry_universal()
        page = api.page
        inventories = 0

        def start_retry(items, query, key):
            nonlocal inventories
            if key == "artifacts":
                inventories += 1
                if inventories == 2:
                    api.run = api.run | {"run_attempt": RETRY + 1, "status": "in_progress", "conclusion": None}
            return page(items, query, key)

        with patch.object(api, "page", side_effect=start_retry):
            self.reject(api, "Build run must have completed successfully")

    def test_rejects_wrong_release_tag_in_id_read_before_uploads(self):
        api = FakeGitHub()
        get = api.get

        def wrong_release(path, **query):
            result = get(path, **query)
            return result | {"tag_name": "v1.5.4"} if path == "/releases/100" else result

        with patch.object(api, "get", side_effect=wrong_release), \
                self.assertRaisesRegex(promoter.PromotionError, "exists without this draft's provenance"):
            self.promote(api)
        self.assertEqual(api.mutations, ["/git/refs", "/releases"])


class GitHubTests(unittest.TestCase):
    def test_release_discovery_propagates_permission_errors(self):
        api = promoter.GitHub("test-token")
        marker = promoter.provenance(RUN_ID, ATTEMPT, SOURCE)
        for status in (401, 403):
            error = HTTPError("https://api.github.com/releases", status, "Permission denied", {}, None)
            with self.subTest(status=status), error, patch.object(api.opener, "open", side_effect=error), \
                    self.assertRaisesRegex(promoter.PromotionError, f"failed with HTTP {status}"):
                promoter.find_draft(api, TAG, marker)

    def test_job_log_request_rejects_missing_permissions(self):
        api = promoter.GitHub("test-token")
        for status in (403, 404):
            error = HTTPError("https://api.github.com/actions/jobs/42/logs", status, "Unavailable", {}, None)
            with self.subTest(status=status), patch.object(api, "request", side_effect=error), \
                    self.assertRaisesRegex(promoter.PromotionError, f"failed with HTTP {status}"):
                api.job_log(42)

    def test_job_log_redirect_uses_no_api_credentials(self):
        api = promoter.GitHub("test-token")
        url = "https://downloads.example.com/temporary-log"
        error = HTTPError("https://api.github.com/actions/jobs/42/logs", 302, "Redirect", {"Location": url}, None)
        with patch.object(api, "request", side_effect=error) as request, patch.object(api.opener, "open") as open_log:
            self.assertIs(api.job_log(42), open_log.return_value)
        request.assert_called_once_with("/actions/jobs/42/logs")
        open_log.assert_called_once_with(url, timeout=120)


class SourceTests(unittest.TestCase):
    def test_retry_source_only_allows_regular_promoter_script_updates(self):
        def git(*args):
            return subprocess.check_output(["git", "-c", "user.name=Fixture", "-c", "user.email=test@example.com",
                                            "-c", "commit.gpgsign=false", *args], text=True).strip()

        with TemporaryDirectory() as work, chdir(work):
            git("init", "-q")
            git("config", "core.filemode", "true")
            cargo = Path("Cargo.toml")
            pubspec = Path("flutter/pubspec.yaml")
            build_workflow = Path(".github/workflows/flutter-build.yml")
            release_workflow = Path(".github/workflows/release-promote.yml")
            for file in (pubspec, build_workflow, *(Path(path) for path in promoter.PROMOTER_SCRIPTS)):
                file.parent.mkdir(parents=True, exist_ok=True)
            cargo.write_text(f'[package]\nversion = "{VERSION}"\n')
            pubspec.write_text(f"version: {VERSION}+1\n")
            build_workflow.write_text(f'env:\n  VERSION: "{VERSION}"\n')
            git("add", "--all")
            git("commit", "-qm", "Candidate before promoter was introduced")
            original = git("rev-parse", "HEAD")

            for path in promoter.PROMOTER_FILES:
                Path(path).write_text("original\n")
            git("add", "--all")
            git("commit", "-qm", "Candidate with promoter")
            candidate = git("rev-parse", "HEAD")
            self.assertEqual(promoter.verify_source(original, candidate, candidate, TAG), VERSION)

            first_script, second_script = map(Path, sorted(promoter.PROMOTER_SCRIPTS))
            for fault in ("scripts only", "different source", "build workflow", "release workflow", "symlink", "mode"):
                with self.subTest(fault=fault), patch.object(promoter, "RETRY_SOURCE", candidate):
                    git("reset", "--hard", candidate)
                    first_script.write_text("changed\n")
                    second_script.write_text("changed\n")
                    if fault == "build workflow":
                        build_workflow.write_text('env:\n  VERSION: "different"\n')
                    elif fault == "release workflow":
                        release_workflow.write_text("changed\n")
                    elif fault == "symlink":
                        first_script.unlink()
                        first_script.symlink_to("other.py")
                    elif fault == "mode":
                        first_script.chmod(0o755)
                    git("add", "--all")
                    git("commit", "-qm", fault)
                    checkout = git("rev-parse", "HEAD")
                    with patch.object(promoter, "APPLE_RETRY_SOURCE", candidate), \
                            patch.object(promoter, "RETRY_SOURCE", "f" * 40):
                        if fault in ("build workflow", "symlink", "mode"):
                            with self.assertRaisesRegex(promoter.PromotionError, "Unexpected source change"):
                                promoter.verify_source(candidate, checkout, checkout, TAG)
                        elif fault == "release workflow":
                            self.assertEqual(promoter.verify_source(candidate, checkout, checkout, TAG), VERSION)
                    if fault == "scripts only":
                        self.assertEqual(promoter.verify_source(candidate, checkout, checkout, TAG), VERSION)
                    elif fault == "different source":
                        with patch.object(promoter, "RETRY_SOURCE", "f" * 40), \
                                self.assertRaisesRegex(promoter.PromotionError, "Unexpected source change"):
                            promoter.verify_source(candidate, checkout, checkout, TAG)
                    else:
                        with self.assertRaisesRegex(promoter.PromotionError, "Unexpected source change"):
                            promoter.verify_source(candidate, checkout, checkout, TAG)


if __name__ == "__main__":
    unittest.main()
