"""Sign and stage the release assets downloaded by a TcDesk version tag build."""

import os
from pathlib import Path
import re
import sys

from promote_client_release import (
    EXPECTED_PAYLOAD_COUNT, GitHub, MAX_RELEASE_ASSET_BYTES, PromotionError, REPO, SHA, TAG, expected_assets,
    git, release_assets, release_key, require, signed_assets, verify_draft, verify_release_asset,
)


CHECKSUM_FILES = ("SHA256SUMS", "SHA256SUMS.sig")


def tag_payloads(downloads, version):
    expected = expected_assets(version)
    present = {path.name for path in downloads.iterdir()} if downloads.exists() else set()
    unexpected = sorted(present - expected.keys())
    require(not unexpected, f"Unexpected release artifacts: {', '.join(unexpected)}")
    require(present, "No release artifacts were produced")
    payloads = []
    for name in sorted(present):
        wrapper = downloads / name
        require(wrapper.is_dir() and not wrapper.is_symlink(), f"Invalid release artifact {name}")
        files = list(wrapper.iterdir())
        require({file.name for file in files} in expected[name],
                f"Missing or unexpected files in release artifact {name}")
        for file in files:
            require(file.is_file() and not file.is_symlink() and 0 < file.stat().st_size <= MAX_RELEASE_ASSET_BYTES,
                    f"Invalid release asset {file.name}")
        payloads.extend(files)
    missing = sorted(expected.keys() - present)
    return payloads, missing


def has_source_marker(body, source_sha):
    pattern = re.compile(
        rf"^<!-- tcdesk-tag-release repo={re.escape(REPO)} run=[1-9][0-9]* sha={re.escape(source_sha)} -->$"
    )
    return sum(1 for line in (body or "").splitlines() if pattern.fullmatch(line)) == 1


def verify_tag_release(release, tag, source_sha, *, marker=None, allow_untagged_draft=False):
    tag_name = release.get("tag_name")
    tag_ok = tag_name == tag or (
        allow_untagged_draft and release.get("draft") is True
        and isinstance(tag_name, str) and tag_name.startswith("untagged-")
    )
    body = release.get("body") or ""
    provenance_ok = (body.splitlines().count(marker) == 1 if marker is not None
                     else has_source_marker(body, source_sha))
    require(
        tag_ok and isinstance(release.get("draft"), bool)
        and release.get("prerelease") is False and provenance_ok,
        f"Release {tag} already exists without this tag build's provenance",
    )
    release_id = release.get("id")
    require(isinstance(release_id, int) and release_id > 0, f"Invalid release ID for {tag}")
    return release_id


def find_tag_release(api, tag, source_sha):
    releases = [
        release for release in api.pages("/releases")
        if release.get("tag_name") == tag
        or (release.get("draft") is True and has_source_marker(release.get("body"), source_sha))
    ]
    require(len(releases) <= 1, f"Multiple releases already use tag {tag}")
    if not releases:
        return None
    release_id = verify_tag_release(releases[0], tag, source_sha, allow_untagged_draft=True)
    return release_id, releases[0]


def asset_matches(asset, name, files):
    if asset.get("name") != name or name not in files:
        return False
    file, digest = files[name]
    return (
        asset.get("state") == "uploaded"
        and asset.get("size") == file.stat().st_size
        and asset.get("digest") == digest
    )


def stage_tag_release(api, source_sha, tag, files, marker, notes, verify_tag, *, publish=False, draft_id=None):
    def writable_release():
        release = api.get(f"/releases/{release_id}")
        if draft_id is not None:
            require(verify_draft(release, tag, marker) == draft_id, "Local Apple draft changed")
        require(verify_tag_release(release, tag, source_sha, allow_untagged_draft=True) == release_id,
                "Release ID changed")
        require(publish or release["draft"], f"Cannot stage a draft over published release {tag}")
        return release

    def delete_release_asset(name):
        asset_id = remote_assets[name].get("id")
        require(isinstance(asset_id, int) and asset_id > 0, f"Invalid asset ID for {name!r}")
        writable_release()
        api.delete(f"/releases/assets/{asset_id}")
        del remote_assets[name]

    found = find_tag_release(api, tag, source_sha)
    if draft_id is not None:
        require(not publish and found and verify_draft(found[1], tag, marker) == draft_id,
                "Local Apple draft is missing or changed")
    remote_assets = {}
    if found is not None:
        release_id, existing_release = found
        require(publish or existing_release["draft"], f"Cannot stage a draft over published release {tag}")
        for asset in api.pages(f"/releases/{release_id}/assets"):
            name = asset["name"]
            require(name not in remote_assets, f"Duplicate release asset {name!r}")
            remote_assets[name] = asset
        for name in remote_assets:
            if name not in CHECKSUM_FILES:
                require(name in files, f"Unexpected release asset {name!r}")
    else:
        release_id = None

    changed_payloads = [
        name for name in files
        if name not in CHECKSUM_FILES
        and (name not in remote_assets or not asset_matches(remote_assets[name], name, files))
    ]
    if release_id is not None and not changed_payloads:
        for name in CHECKSUM_FILES:
            if name in remote_assets:
                verify_release_asset(remote_assets[name], name, files)

    verify_tag()
    if release_id is None:
        release = api.post("/releases", {
            "tag_name": tag,
            "target_commitish": source_sha,
            "name": f"TcDesk {tag}",
            "body": notes,
            "draft": True,
            "prerelease": False,
        })
        release_id = verify_tag_release(release, tag, source_sha, marker=marker)

    if changed_payloads:
        # Remove old checksums before modifying payloads so retries always regenerate both files cleanly.
        for name in reversed(CHECKSUM_FILES):
            if name in remote_assets:
                delete_release_asset(name)
        for name in changed_payloads:
            if name in remote_assets:
                delete_release_asset(name)

    upload_order = [name for name in files if name not in CHECKSUM_FILES] + [
        name for name in CHECKSUM_FILES if name in files
    ]
    for name in upload_order:
        if name in remote_assets:
            continue
        writable_release()
        verify_release_asset(api.upload(release_id, files[name][0]), name, files)

    verify_tag()
    require(release_assets(api, release_id, files) == set(files), "Release assets are incomplete")
    release = writable_release()
    target_draft = not publish
    needs_patch = (
        release.get("body") != notes
        or release.get("tag_name") != tag
        or release.get("draft") != target_draft
    )
    if needs_patch:
        # Always include tag_name when patching a draft so GitHub does not replace it with untagged-*.
        updated = api.patch(f"/releases/{release_id}", {
            "tag_name": tag,
            "target_commitish": source_sha,
            "name": f"TcDesk {tag}",
            "body": notes,
            "draft": target_draft,
            "prerelease": False,
        })
        require(verify_tag_release(updated, tag, source_sha, marker=marker) == release_id
                and updated.get("draft") is target_draft, "Release update failed verification")

    release = api.get(f"/releases/{release_id}")
    require(verify_tag_release(release, tag, source_sha, marker=marker) == release_id
            and release.get("draft") is target_draft, "Release final state failed verification")
    return release_id


def stage_tag(api, run_id, source_sha, tag, downloads, key, *, publish=False, draft_id=None):
    def verify_tag():
        # Annotated tags advertise a separate peeled commit after the tag object.
        ref = f"refs/tags/{tag}"
        refs = git("ls-remote", f"https://github.com/{REPO}.git", ref, ref + "^{}")
        targets = {name: sha for sha, name in (line.split("\t") for line in refs.splitlines())}
        require(targets.get(ref + "^{}", targets.get(ref)) == source_sha,
                "Release tag no longer points to the build commit")

    verify_tag()
    payloads, missing = tag_payloads(downloads, tag[1:])
    if draft_id is not None:
        require(not missing and len(payloads) == EXPECTED_PAYLOAD_COUNT, "Incomplete local Apple release")
    files = signed_assets(key, tag, payloads, downloads, expected_count=len(payloads))
    # Re-running the staging job increments the attempt but keeps the run and commit.
    marker = f"<!-- tcdesk-tag-release repo={REPO} run={run_id} sha={source_sha} -->"
    deferred_note = ""
    if missing:
        omitted = ", ".join(f"`{name}`" for name in missing)
        deferred_note = (
            f"\nUnavailable targets in this build were skipped ({omitted}). "
            "Re-running failed jobs adds their packages and regenerates `SHA256SUMS` and `SHA256SUMS.sig`.\n"
        )
    notes = f"""{marker}
TcDesk build from commit {source_sha}.

For an interactive terminal, download tcdesk-cli for your OS and architecture. See the [CLI instructions](https://github.com/{REPO}/blob/{source_sha}/docs/client-release.md#interactive-terminal).

Apple notarized the signed macOS DMGs and terminal CLI binaries when included. Android APKs are signed with the TcDesk release key. Windows EXE and MSI packages and the iOS IPA are unsigned.
{deferred_note}
Check SHA256SUMS against the downloaded asset. If you're upgrading from 1.5.9, you may need to download the package for your platform from this page. Starting with 1.5.10, the update prompt downloads a compatible package directly when one is available.

On first startup, the installed desktop service automatically requests enrollment from the built-in management server. A system administrator approves enrollment once. Enrolled devices apply signed settings automatically. A separate managed password is provisioned only for new, verified enrollments that the device administrator authorized in advance. Upgrading preserves existing enrollment and does not grant password access.
"""
    publish = publish and not missing
    release_id = stage_tag_release(api, source_sha, tag, files, marker, notes, verify_tag,
                                   publish=publish, draft_id=draft_id)
    state = "published" if publish else "draft"
    print(f"Verified {state} release {release_id} for {tag} from build {run_id}.")
    return release_id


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
    stage_tag(GitHub(token), run_id, source_sha, tag, downloads, key, publish=os.environ["GITHUB_EVENT_NAME"] == "push")


if __name__ == "__main__":
    try:
        main()
    except (PromotionError, OSError, KeyError, TypeError, ValueError) as error:
        print(f"Staging failed: {error}", file=sys.stderr)
        sys.exit(1)
