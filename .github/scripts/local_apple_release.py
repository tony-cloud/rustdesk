"""Complete the v1.5.13 draft with a verified tag build and five locally built Apple downloads."""

import hashlib
import os
from pathlib import Path
import re
import sys
import zipfile

from promote_client_release import (
    BUILD_WORKFLOW, DIGEST, EXPECTED_PAYLOAD_COUNT, GitHub, LOCAL_APPLE_TAG as TAG, LOCAL_APPLE_WRAPPERS,
    MAX_PROMOTION_BYTES, MAX_RELEASE_ASSET_BYTES, PromotionError, REPO, SHA, artifact_inventory,
    expected_assets, extract_archive, git, release_key, require, require_space, sha256, timestamp,
    verify_artifacts, verify_draft, verify_job_history, verify_producers, verify_release_asset, verify_run,
)
from stage_tag_release import stage_tag, tag_payloads


EXPECTED = expected_assets(TAG[1:])
HOSTED = {name: variants for name, variants in EXPECTED.items() if name not in LOCAL_APPLE_WRAPPERS}
APPLE = {name: wrapper for wrapper in LOCAL_APPLE_WRAPPERS for name in EXPECTED[wrapper][0]}


def verify_build(api, run_id, attempt, source_sha):
    repo = api.get("")
    workflow = api.get(f"/actions/workflows/{Path(BUILD_WORKFLOW).name}")
    require(repo.get("full_name") == REPO and workflow.get("path") == BUILD_WORKFLOW,
            "Unexpected release repository or workflow")
    run = api.get(f"/actions/runs/{run_id}")
    require(verify_run(run, run_id, repo["id"], workflow["id"], source_sha, local_apple=True) == (attempt, TAG),
            "The current build attempt does not match the requested attempt")
    return repo["id"], workflow["id"], run["run_started_at"]


def verify_apple(downloads, pin):
    payloads, missing = tag_payloads(downloads, TAG[1:])
    require(not missing and len(payloads) == EXPECTED_PAYLOAD_COUNT, "Incomplete local Apple release")
    checksums = "".join(f"{sha256(downloads / APPLE[name] / name)}  {name}\n" for name in sorted(APPLE))
    require(hashlib.sha256(checksums.encode("ascii")).hexdigest() == pin,
            "The Apple downloads differ from the local checksum file")


def prepare(api, run_id, attempt, source_sha, draft_id, pin, downloads):
    build = verify_build(api, run_id, attempt, source_sha)
    repo_id, workflow_id, started = build
    run, selected, _ = verify_job_history(api, run_id, attempt, repo_id, workflow_id, source_sha, TAG, local_apple=True)
    require(run.get("run_started_at") == started, "Build attempt start changed")

    def inventory():
        items = api.pages(f"/actions/runs/{run_id}/artifacts", "artifacts")
        return verify_artifacts(items, HOSTED, run_id, repo_id, source_sha, TAG,
                                timestamp(started, "build start") if attempt == 1 else None)

    artifacts = inventory()
    if attempt > 1:
        verify_producers(api, artifacts, selected, LOCAL_APPLE_WRAPPERS)

    marker = f"<!-- tcdesk-tag-release repo={REPO} run={run_id} sha={source_sha} -->"
    require(verify_draft(api.get(f"/releases/{draft_id}"), TAG, marker) == draft_id, "Unexpected draft ID")
    assets = {}
    for asset in api.pages(f"/releases/{draft_id}/assets"):
        name = asset["name"]
        require(name not in assets, f"Duplicate draft asset {name!r}")
        assets[name] = asset
    require(APPLE.keys() <= assets.keys(), "Missing Apple downloads in the draft")

    downloads.mkdir()
    remaining = MAX_PROMOTION_BYTES
    for name, wrapper in sorted(APPLE.items()):
        asset = assets[name]
        size, asset_id = asset.get("size"), asset.get("id")
        require(type(size) is int and 0 < size <= min(remaining, MAX_RELEASE_ASSET_BYTES)
                and type(asset_id) is int and asset_id > 0 and asset.get("state") == "uploaded"
                and DIGEST.fullmatch(asset.get("digest") or ""), f"Invalid Apple asset {name!r}")
        require_space(downloads, size, name)
        output = downloads / wrapper / name
        output.parent.mkdir(exist_ok=True)
        api.download(asset_id, size, output, release_asset=True)
        verify_release_asset(asset, name, {name: (output, f"sha256:{sha256(output)}")})
        remaining -= size

    for name, variants in sorted(HOSTED.items()):
        artifact = artifacts[name]
        size = artifact["size_in_bytes"]
        require_space(downloads, size, name)
        archive = downloads / "artifact.zip"
        api.download(artifact["id"], size, archive)
        require(archive.stat().st_size == size and f"sha256:{sha256(archive)}" == artifact["digest"],
                f"ZIP size or digest mismatch for {name!r}")
        output = downloads / name
        output.mkdir()
        remaining -= extract_archive(archive, output, variants, name, remaining)
        archive.unlink()

    verify_apple(downloads, pin)
    require(artifact_inventory(inventory()) == artifact_inventory(artifacts), "Build artifacts changed")
    require(verify_build(api, run_id, attempt, source_sha) == build, "Build changed during verification")


def main(action):
    source_sha = os.environ["RELEASE_COMMIT"]
    require(os.environ["GITHUB_REPOSITORY"] == REPO and os.environ["GITHUB_REF"] == f"refs/tags/{TAG}"
            and os.environ["GITHUB_EVENT_NAME"] == "workflow_dispatch" and TAG == "v" + os.environ["RELEASE_VERSION"]
            and SHA.fullmatch(source_sha) and os.environ["GITHUB_SHA"] == source_sha,
            f"Dispatch the completion workflow on {TAG}")
    inputs = [os.environ[name] for name in ("BUILD_RUN_ID", "BUILD_RUN_ATTEMPT", "DRAFT_ID")]
    pin = os.environ["APPLE_SHA256"]
    require(all(re.fullmatch(r"[1-9][0-9]*", value) for value in inputs) and re.fullmatch(r"[0-9a-f]{64}", pin),
            "Invalid build run ID, attempt, draft ID or Apple checksum digest")
    run_id, attempt, draft_id = map(int, inputs)
    api = GitHub(os.environ["GH_TOKEN"])
    downloads = Path(os.environ["RUNNER_TEMP"]) / "tcdesk-payloads"
    if action == "prepare":
        require(git("rev-parse", "HEAD").strip() == source_sha, "Unexpected release checkout SHA")
        prepare(api, run_id, attempt, source_sha, draft_id, pin, downloads)
    else:
        require(action == "stage", "Expected prepare or stage")
        verify_apple(downloads, pin)
        verify_build(api, run_id, attempt, source_sha)
        stage_tag(api, run_id, source_sha, TAG, downloads, release_key(), publish=False, draft_id=draft_id)


if __name__ == "__main__":
    try:
        main(*sys.argv[1:])
    except (PromotionError, zipfile.BadZipFile, OSError, KeyError, TypeError, ValueError) as error:
        print(f"Local Apple release failed: {error}", file=sys.stderr)
        sys.exit(1)
