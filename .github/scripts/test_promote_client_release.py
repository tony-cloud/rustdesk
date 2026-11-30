"""Local promotion tests with fake GitHub responses and small ZIP fixtures."""

import hashlib
from io import BytesIO
from pathlib import Path
import stat
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch
from urllib.error import HTTPError
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo

import promote_client_release as promoter


RUN_ID = 170
ATTEMPT = 2
SOURCE = "a" * 40
CHECKOUT = "b" * 40
BRANCH = "test/release"
TAG = "v1.5.3"
VERSION = "1.5.3"
START = "2026-01-01T10:00:00Z"
CREATED = "2026-01-01T10:05:00Z"


def zip_bytes(files, contents=b"fixture data"):
    buffer = BytesIO()
    with ZipFile(buffer, "w", compression=ZIP_DEFLATED) as archive:
        for file in files:
            archive.writestr(file, contents)
    return buffer.getvalue()


class FakeGitHub:
    def __init__(self):
        self.run = {
            "id": RUN_ID, "repository": {"id": 10}, "head_repository": {"id": 10},
            "workflow_id": 20, "path": promoter.BUILD_WORKFLOW, "head_sha": SOURCE,
            "head_branch": BRANCH, "event": "workflow_dispatch", "run_attempt": ATTEMPT,
            "status": "completed", "conclusion": "success", "run_started_at": START,
        }
        self.jobs = []
        for name in sorted(promoter.REQUIRED_JOBS | {"stage-release"}):
            self.jobs.append({
                "name": name, "run_id": RUN_ID, "run_attempt": ATTEMPT, "head_sha": SOURCE,
                "status": "completed", "conclusion": "skipped" if name == "stage-release" else "success",
                "steps": [{"name": label, "status": "completed", "conclusion": "success"}
                          for label in promoter.REQUIRED_STEPS.get(name, ())],
            })
        self.artifacts = []
        self.archives = {}
        for index, (name, variants) in enumerate(promoter.expected_assets(VERSION).items(), 1):
            self.artifacts.append({
                "name": name, "id": index, "expired": False, "created_at": CREATED,
                "workflow_run": {"id": RUN_ID, "head_branch": BRANCH, "head_sha": SOURCE,
                                 "repository_id": 10, "head_repository_id": 10},
            })
            self.set_archive(name, zip_bytes(sorted(variants[-1])))
        self.artifacts.append({"name": "bridge-artifact"})
        self.tag = None
        self.release = None
        self.other_releases = []
        self.list_draft = True
        self.assets = {}
        self.uploaded = {}
        self.mutations = []
        self.interrupt_after = None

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
        if path in (f"/actions/runs/{RUN_ID}", f"/actions/runs/{RUN_ID}/attempts/{ATTEMPT}"):
            return self.run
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
        refs = {f"heads/{BRANCH}": SOURCE, "heads/master": CHECKOUT, f"tags/{TAG}": self.tag}
        if path.startswith("/git/ref/"):
            ref = path.removeprefix("/git/ref/")
            if refs[ref] is None and missing_ok:
                return None
            assert refs[ref] is not None, f"Missing fake ref {ref}"
            return {"ref": f"refs/{ref}", "object": {"type": "commit", "sha": refs[ref]}}
        raise AssertionError(path)

    def pages(self, path, key=None):
        if path == f"/actions/runs/{RUN_ID}/attempts/{ATTEMPT}/jobs" and key == "jobs":
            return iter(self.jobs)
        if path == f"/actions/runs/{RUN_ID}/artifacts" and key == "artifacts":
            return iter(self.artifacts)
        if path == "/releases":
            return promoter.GitHub.pages(self, path)
        if path == "/releases/100/assets":
            return iter(self.assets.values())
        raise AssertionError(path)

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

    def upload(self, release_id, file):
        assert release_id == 100 and self.release["draft"] and file.name not in self.assets
        if self.interrupt_after is not None and len(self.assets) == self.interrupt_after:
            raise promoter.PromotionError("Upload interrupted")
        self.mutations.append(file.name)
        self.uploaded[file.name] = file.read_bytes()
        asset = {"name": file.name, "state": "uploaded", "size": file.stat().st_size,
                 "digest": f"sha256:{promoter.sha256(file)}"}
        self.assets[file.name] = asset
        return asset


class PromotionTests(unittest.TestCase):
    def promote(self, api):
        with TemporaryDirectory() as work, patch.object(promoter, "verify_source", return_value=VERSION), \
                patch.object(promoter, "git"), patch.dict(promoter.os.environ, {"GITHUB_STEP_SUMMARY": ""}), \
                patch("builtins.print"):
            promoter.promote(api, RUN_ID, SOURCE, CHECKOUT, TAG, Path(work))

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
        self.promote(api)
        self.assertEqual(len(api.assets), 29)
        self.assertEqual(len(api.mutations), 26)
        self.assertEqual({name: api.assets[name] for name in partial}, partial)
        checksums = api.uploaded["SHA256SUMS"].decode("ascii").splitlines()
        self.assertEqual(checksums, [f"{hashlib.sha256(content).hexdigest()}  {name}"
                                    for name, content in sorted(api.uploaded.items()) if name != "SHA256SUMS"])
        api.mutations.clear()
        self.promote(api)
        self.assertEqual(api.mutations, [])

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


if __name__ == "__main__":
    unittest.main()
