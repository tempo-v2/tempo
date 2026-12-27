#!/usr/bin/env python3
"""Verify the offline schema-113 archive and stage a finite, dataset-bound score import.

Run before the stopped upgrade. The sidecar has no serving-time consumer. Preserve
the archive and remove this reproducible sidecar after migration verification.
"""
import argparse
from contextlib import closing
import gzip
import hashlib
import json
import os
from pathlib import Path
import shutil
import sqlite3
import tempfile

LIMIT = 128 << 20
FRAME_LIMIT = 100_000


def require(ok, message):
    if not ok:
        raise ValueError(message)


def verify(path, size, expected):
    require(path.stat().st_size == size, f"Unexpected size of {path}")
    digest = hashlib.sha256()
    with path.open("rb") as contents:
        for block in iter(lambda: contents.read(1 << 20), b""):
            digest.update(block)
    require(digest.hexdigest() == expected, f"Digest mismatch for {path}")


def source_image(manifest, temp):
    receipt = json.loads(manifest.read_text())
    require(receipt["source"]["schema"] == 113, "Expected schema 113 archive")
    require(receipt["archive"] == "tactic-predecessor.sqlite3.gz", "Unexpected archive name")
    archive = manifest.parent / receipt["archive"]
    verify(archive, receipt["bytes"], receipt["sha256"])
    image = manifest.parent / "tempo.sqlite3"
    size = receipt["sqlite_bytes"]
    if not image.exists():
        require(shutil.disk_usage(temp).free > size + LIMIT, "Insufficient staging space")
        image = temp / "decompressed.sqlite3"
        with gzip.open(archive) as src, image.open("xb") as dest:
            for block in iter(lambda: src.read(1 << 20), b""):
                require(dest.tell() + len(block) <= size, "Expanded image too large")
                dest.write(block)
    verify(image, size, receipt["sqlite_sha256"])
    return image, receipt["source"]["dataset"]


def readonly(path):
    return closing(sqlite3.connect(path.resolve().as_uri() + "?mode=ro&immutable=1", uri=True))


def stage(manifest, database):
    target = Path(str(database) + ".trend-history")
    require(not target.exists(), "Remove or preserve the existing staged trends file first")
    with tempfile.TemporaryDirectory(dir=database.parent) as tmp:
        image, dataset = source_image(manifest, Path(tmp))
        with readonly(database) as db:
            require(db.execute("SELECT dataset FROM metadata").fetchone() == (dataset,),
                    "Archive belongs to a different dataset")
        staged = Path(tmp) / "scores"
        digest = hashlib.sha256()
        count = partial = 0
        with readonly(image) as source, staged.open("xb") as out:
            require(source.execute("PRAGMA user_version").fetchone() == (113,)
                    and source.execute("SELECT dataset FROM metadata").fetchone() == (dataset,),
                    "Archive identity mismatch")
            # The accepted cursor advances once per scored legal move. Up to
            # two subsequent review turns can advance it beyond a full frame.
            rows = source.execute("""
                SELECT game_id,candidates,engine,scores,exchange_variations,legal,
                       cursor,review_saved,outcome,ply,position_id,fen,played
                FROM simple_game_tactic_work
                WHERE revision=2 AND collection_detector_revision IS NULL
                  AND cutoff_excluded=0 AND engine IS NOT NULL AND cursor>0
                  AND json_valid(scores) AND json_valid(legal) AND json_valid(candidates)
                ORDER BY id""")
            for (game, candidates, engine, scores, variations, moves, cursor,
                 reviewed, outcome, ply, position, fen, played) in rows:
                finding, legal, roots = map(json.loads, (candidates, moves, scores))
                if (not isinstance(finding, dict) or not isinstance(legal, list)
                        or not isinstance(roots, list) or not roots
                        or (finding.get("ply"), finding.get("position"), finding.get("fen"),
                            finding.get("played"), finding.get("legal")) != (ply, position, fen, played, legal)
                        or not isinstance(cursor, int) or cursor > len(legal) + 2
                        or len(roots) != min(cursor, len(legal))
                        or any(not isinstance(root, dict) or root.get("first_move") != move
                               for root, move in zip(roots, legal))):
                    continue
                if len(roots) < len(legal):
                    if reviewed or outcome is not None:
                        continue
                    partial += 1
                line = json.dumps([game, finding, engine, scores, variations],
                                  separators=(",", ":")).encode() + b"\n"
                count += 1
                require(count <= FRAME_LIMIT and out.tell() + len(line) <= LIMIT,
                        "Score staging budget exceeded")
                digest.update(line)
                out.write(line)
            out.write(json.dumps([dataset, count, digest.hexdigest()]).encode())
        os.chmod(staged, 0o600)
        os.link(staged, target)
        return dict(file=str(target), frames=count, partial_frames=partial, bytes=target.stat().st_size,
                    payload_sha256=digest.hexdigest())


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive", required=True, type=Path, help="tactic-predecessor.json")
    parser.add_argument("--database", required=True, type=Path, help="stopped predecessor path")
    args = parser.parse_args()
    print(json.dumps(stage(args.archive, args.database), indent=2))
