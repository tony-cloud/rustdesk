"""Stage the corresponding source archives for the packaged libav.js codec."""

import hashlib
import shutil
import zipfile
from pathlib import Path


RELEASE_ROOT = "libav.js-6.11.9.0.2"
RELEASE_SHA256 = "62fdbaad35e49be43f3cd864120b9f540ddc8c4599abef2f26e6c4b0a5d37d3f"


def stage_sources(release_path: Path, destination: Path) -> None:
    with release_path.open("rb") as release:
        digest = hashlib.file_digest(release, "sha256").hexdigest()
        if digest != RELEASE_SHA256:
            raise SystemExit("The libav.js release archive does not match the pinned SHA-256")
        release.seek(0)
        with zipfile.ZipFile(release) as archive:
            prefix = f"{RELEASE_ROOT}/sources/"
            sources = {
                member.filename.removeprefix(prefix): member
                for member in archive.infolist()
                if member.filename.startswith(prefix) and not member.is_dir()
            }
            if "libav.js.tar.xz" not in sources or any(
                Path(name).name != name or not name.endswith((".tar.xz", ".tar.gz", ".tar.bz2", ".zip"))
                for name in sources
            ):
                raise SystemExit("The libav.js release archive does not contain the expected source archives")
            destination.mkdir(parents=True)
            for name, member in sorted(sources.items()):
                with archive.open(member) as source, (destination / name).open("wb") as output:
                    shutil.copyfileobj(source, output)
