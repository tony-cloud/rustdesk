#!/usr/bin/env python3
"""Rebuild the Chinese first-frame fonts offline from sync_fonts.py output.

With fonttools==4.65.0 and brotli==1.2.0 installed, run
python3 subset_startup_fonts.py ../fonts (or pass a packaged Web fonts directory).
"""

import argparse
from io import BytesIO
from pathlib import Path

from fontTools.merge import Merger
from fontTools.subset import Options, Subsetter
from fontTools.ttLib import TTFont

from generate import CHINESE_LOCALES, ROOT, pairs, startup_font


def subset(shards, characters, output):
    missing = set(map(ord, characters))
    parts = []
    for path in sorted(shards.glob("*.woff2")):
        with TTFont(path) as source:
            found = missing.intersection(source.getBestCmap())
            if not found:
                continue
            created = source["head"].created
            options = Options()
            options.name_IDs = [0, 2, 5, 13, 14]
            options.layout_features = []
            subsetter = Subsetter(options)
            subsetter.populate(unicodes=found)
            subsetter.subset(source)
            source.flavor = None
            part = BytesIO()
            source.save(part)
            parts.append(part)
            missing -= found
            if not missing:
                break
    if missing:
        raise ValueError(f"{shards} lacks {''.join(map(chr, sorted(missing)))}")

    font = Merger().merge(parts)
    for name_id in (1, 3, 4, 6):
        name = "TcDeskStartup-Regular" if name_id == 6 else "TcDesk Startup"
        font["name"].setName(name, name_id, 3, 1, 0x409)
    # The merger otherwise timestamps both fields with the current time.
    font.recalcTimestamp = False
    font["head"].created = font["head"].modified = created
    font.flavor = "woff2"
    font.save(output)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fonts", type=Path)
    args = parser.parse_args()
    for language, source in CHINESE_LOCALES.items():
        table = dict(pairs((ROOT / "src/lang" / f"{source}.rs").read_text(encoding="utf-8")))
        characters, output = startup_font(language, table)
        shards = "notosanssc/v37" if language == "zh-cn" else "notosanstc/v36"
        subset(args.fonts / shards, characters, output)
        for stale in output.parent.glob(f"{language}.*.woff2"):
            if stale != output:
                stale.unlink()
