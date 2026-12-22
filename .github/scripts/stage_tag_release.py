"""Sign and stage the release assets downloaded by a TcDesk version tag build."""

import os
from pathlib import Path
import re
import sys

from promote_client_release import (
    GitHub, MAX_RELEASE_ASSET_BYTES, PromotionError, REPO, SHA, TAG, expected_assets,
    git, release_key, require, signed_assets, stage_draft,
)


def tag_payloads(downloads, version):
    expected = expected_assets(version)
    require({path.name for path in downloads.iterdir()} == expected.keys(),
            "Release artifacts do not match the expected set of wrappers")
    payloads = []
    for name, variants in expected.items():
        wrapper = downloads / name
        require(wrapper.is_dir() and not wrapper.is_symlink(), f"Invalid release artifact {name}")
        files = list(wrapper.iterdir())
        require({file.name for file in files} in variants,
                f"Missing or unexpected files in release artifact {name}")
        for file in files:
            require(file.is_file() and not file.is_symlink() and 0 < file.stat().st_size <= MAX_RELEASE_ASSET_BYTES,
                    f"Invalid release asset {file.name}")
        payloads.extend(files)
    return payloads


def stage_tag(api, run_id, source_sha, tag, downloads, key):
    def verify_tag():
        # Annotated tags advertise a separate peeled commit after the tag object.
        ref = f"refs/tags/{tag}"
        refs = git("ls-remote", f"https://github.com/{REPO}.git", ref, ref + "^{}")
        targets = {name: sha for sha, name in (line.split("\t") for line in refs.splitlines())}
        require(targets.get(ref + "^{}", targets.get(ref)) == source_sha,
                "Release tag no longer points to the build commit")

    verify_tag()
    files = signed_assets(key, tag, tag_payloads(downloads, tag[1:]), downloads)
    # Re-running the staging job increments the attempt but keeps the run and commit.
    marker = f"<!-- tcdesk-tag-release repo={REPO} run={run_id} sha={source_sha} -->"
    notes = f"""{marker}
TcDesk build from commit {source_sha}.

For an interactive terminal, download rustdesk-cli for your OS and architecture. See the [CLI instructions](https://github.com/{REPO}/blob/{source_sha}/docs/client-release.md#interactive-terminal).

Apple notarized the signed macOS DMGs and terminal CLI binaries. Android APKs are signed with the TcDesk release key. Windows EXE and MSI packages and the iOS IPA are unsigned.

Check SHA256SUMS against the downloaded asset. If you're upgrading from 1.5.9, you may need to download the package for your platform from this page. Starting with 1.5.10, the update prompt downloads a compatible package directly when one is available.

On first startup, the installed desktop service automatically requests enrollment from the built-in management server. A system administrator approves enrollment once. Enrolled devices apply signed settings automatically. A separate managed password is provisioned only for new, verified enrollments that the device administrator authorized in advance. Upgrading preserves existing enrollment and does not grant password access.
"""
    return stage_draft(api, source_sha, tag, files, marker, notes, verify_tag, tag_build=True)


def main():
    tag = os.environ["GITHUB_REF_NAME"]
    source_sha = os.environ["RELEASE_COMMIT"]
    run_id = os.environ["GITHUB_RUN_ID"]
    require(os.environ["GITHUB_REPOSITORY"] == REPO and os.environ["GITHUB_REF"] == f"refs/tags/{tag}"
            and os.environ["GITHUB_EVENT_NAME"] in ("push", "workflow_dispatch")
            and TAG.fullmatch(tag) and tag == "v" + os.environ["RELEASE_VERSION"]
            and SHA.fullmatch(source_sha) and re.fullmatch(r"[1-9][0-9]*", run_id),
            "Staging requires a TcDesk release tag matching the build version")
    token = os.environ["GH_TOKEN"]
    require(token, "GitHub Actions did not provide the release token")
    key = release_key()
    require(git("rev-parse", "HEAD").strip() == source_sha, "Unexpected release checkout SHA")
    downloads = Path(os.environ["RUNNER_TEMP"]) / "tcdesk-payloads"
    release_id = stage_tag(GitHub(token), run_id, source_sha, tag, downloads, key)
    print(f"Verified draft release {release_id} for {tag} from build {run_id}.")


if __name__ == "__main__":
    try:
        main()
    except (PromotionError, OSError, KeyError, TypeError, ValueError) as error:
        print(f"Staging failed: {error}", file=sys.stderr)
        sys.exit(1)
