"""Exercise the separate download and signing steps with small GitHub fixtures."""

import hashlib
import os
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import local_apple_release as local
import promote_client_release as promoter
import stage_tag_release as tagged
import test_promote_client_release as fixtures


class LocalAppleTests(unittest.TestCase):
    def setUp(self):
        self.enterContext(patch.multiple(fixtures, BRANCH=local.TAG, TAG=local.TAG, VERSION=local.TAG[1:]))
        self.work = Path(self.enterContext(TemporaryDirectory()))
        self.api = api = fixtures.FakeGitHub()
        api.run["event"] = "push"
        api.artifacts = [a for a in api.artifacts if a["name"] not in local.LOCAL_APPLE_WRAPPERS]
        for wrapper in local.LOCAL_APPLE_WRAPPERS:
            api.producer(wrapper).update(conclusion="skipped", steps=[], runner_id=None, runner_name=None)
        marker = f"<!-- tcdesk-tag-release repo={local.REPO} run={fixtures.RUN_ID} sha={fixtures.SOURCE} -->"
        api.release = {"id": 100, "draft": True, "prerelease": False, "tag_name": local.TAG, "body": marker}
        checksums = b""
        for name in sorted(local.APPLE):
            file = self.work / name
            file.write_bytes(name.encode("ascii"))
            api.upload(100, file)
            checksums += f"{promoter.sha256(file)}  {name}\n".encode("ascii")
        api.mutations.clear()
        download = api.download

        def download_asset(asset_id, size, output, *, release_asset=False):
            if release_asset:
                asset, = (a for a in api.assets.values() if a["id"] == asset_id)
                output.write_bytes(api.uploaded[asset["name"]])
            else:
                download(asset_id, size, output)

        api.download = download_asset
        self.enterContext(patch.dict(os.environ, {
            "GITHUB_REPOSITORY": local.REPO, "GITHUB_REF": f"refs/tags/{local.TAG}",
            "GITHUB_EVENT_NAME": "workflow_dispatch", "RELEASE_VERSION": local.TAG[1:],
            "GITHUB_SHA": fixtures.SOURCE, "RELEASE_COMMIT": fixtures.SOURCE, "BUILD_RUN_ID": str(fixtures.RUN_ID),
            "BUILD_RUN_ATTEMPT": "1", "DRAFT_ID": "100", "APPLE_SHA256": hashlib.sha256(checksums).hexdigest(),
            "RUNNER_TEMP": str(self.work), "GH_TOKEN": "fixture",
        }, clear=True))
        self.enterContext(patch.object(local, "GitHub", return_value=api))
        self.enterContext(patch.object(local, "git", return_value=fixtures.SOURCE))
        self.enterContext(patch.object(tagged, "git", return_value=f"{fixtures.SOURCE}\trefs/tags/{local.TAG}\n"))
        key = promoter.Ed25519PrivateKey.from_private_bytes(fixtures.TEST_SEED)
        self.signer = self.enterContext(patch.object(local, "release_key", return_value=key))

    def test_successful_retry_reuses_original_build_and_never_publishes(self):
        self.api.retry_universal()
        os.environ["BUILD_RUN_ATTEMPT"] = "2"
        local.main("prepare")
        self.signer.assert_not_called()
        self.assertEqual(self.api.mutations, [])
        local.main("stage")
        self.assertTrue(self.api.release["draft"])
        self.assertIn(f"run={fixtures.RUN_ID} sha={fixtures.SOURCE}", self.api.release["body"])
        self.assertEqual(len(self.api.assets), 47)
        self.assertEqual(len(self.api.uploaded["SHA256SUMS"].splitlines()), 45)
        self.assertTrue(self.api.uploaded["SHA256SUMS.sig"])

    def test_rejects_another_build_or_unverified_producers(self):
        for obj, changes in (
            (self.api.run, {"event": "workflow_dispatch"}),
            (self.api.run, {"head_branch": "master"}),
            (self.api.run, {"head_sha": fixtures.CHECKOUT}),
            (self.api.release, {"body": "other draft"}),
            (self.api.release, {"draft": False}),
            (self.api.producer("release-windows-x86_64")["steps"][0], {"conclusion": "skipped"}),
            (self.api.producer(fixtures.UNIVERSAL)["steps"][1], {"conclusion": "skipped"}),
            (os.environ, {"BUILD_RUN_ATTEMPT": "2"}),
        ):
            with self.subTest(changes=changes), patch.dict(obj, changes), self.assertRaises(promoter.PromotionError):
                local.main("prepare")
        self.signer.assert_not_called()
        self.assertEqual(self.api.mutations, [])

    def test_skipped_appimage_matrix_requires_both_architectures_in_the_retry(self):
        api = self.api
        api.retry_universal()
        skipped = next(job for job in api.jobs if job["name"] == "stage-release")
        api.jobs.append(skipped | {"id": 999, "name": "build / Build appimage ${{ matrix.job.target }}"})
        images = [api.producer(f"release-appimage-{arch}") for arch in promoter.ARCHES]
        api.rosters[1] = [job for job in api.jobs if job not in images]
        api.rosters[2].extend(api.rerun(job) for job in images)
        args = (api, fixtures.RUN_ID, 2, 10, 20, fixtures.SOURCE, local.TAG)
        promoter.verify_job_history(*args, local_apple=True)
        api.rosters[2].pop()
        api.rosters[1].append(images[-1])
        with self.assertRaisesRegex(promoter.PromotionError, "All AppImage jobs must run after"):
            promoter.verify_job_history(*args, local_apple=True)

    def test_rejects_changed_downloads_and_missing_payloads_before_signing(self):
        local.main("prepare")
        with patch.dict(os.environ, {"APPLE_SHA256": "0" * 64}), self.assertRaisesRegex(
                promoter.PromotionError, "differ from the local checksum"):
            local.main("stage")
        (self.work / "tcdesk-payloads" / fixtures.SBOM / "tcdesk.sbom.json").unlink()
        with self.assertRaisesRegex(promoter.PromotionError, "Missing or unexpected files"):
            local.main("stage")
        self.signer.assert_not_called()
        self.assertEqual(self.api.mutations, [])
