#!/usr/bin/env python3
"""Run paired Stockfish searches over a fixed exported Tempo cohort.

The only writable path is the benchmark checkpoint database. Stop with
Control-C or SIGTERM, then repeat the command to resume.
"""
import argparse
import fcntl
import hashlib
import json
from pathlib import Path
import signal
import sqlite3
import sys
import time
import zipfile

DEPTHS = (14, 16, 18)
RUNNER_SHA = "a6ace6235ac62f73961853ab7f215b50bbe4dd01cfe87e182ec92cea5035dd85"


def load_probe(archive):
    with zipfile.ZipFile(archive) as zipped:
        names = [n for n in zipped.namelist() if n.endswith("/tempo_depth_probe.py")]
        if len(names) != 1:
            raise ValueError("Expected one bundled tempo_depth_probe.py")
        source = zipped.read(names[0])
    if hashlib.sha256(source).hexdigest() != RUNNER_SHA:
        raise ValueError("Unexpected version of the evidence runner")
    probe = {"__name__": "bundled_depth_probe"}
    exec(compile(source, "tempo_depth_probe.py", "exec"), probe)
    return probe["analyse"]


def work_items(cohort):
    seen = set()
    followups = set()
    for card in cohort["cards"]:
        for position in card["positions"]:
            fen = position["fen"]
            if not position["root"] and len(followups) < 20:
                if fen not in followups:
                    followups.add(fen)
                    depths = (10, 14) if len(followups) % 2 else (14, 10)
                    for depth in depths:
                        yield fen, depth, "", sorted(position["legal"])
            if fen in seen:
                continue
            seen.add(fen)
            order = len(seen) % len(DEPTHS)
            depths = DEPTHS[order:] + DEPTHS[:order]
            for root in sorted(position["legal"]):
                for depth in depths:
                    yield fen, depth, root, [root]


def open_checkpoint(path, identity):
    db = sqlite3.connect(path)
    with db:
        db.execute("CREATE TABLE IF NOT EXISTS identity (id INTEGER PRIMARY KEY CHECK(id=1), value TEXT)")
        db.execute("CREATE TABLE IF NOT EXISTS searches (fen TEXT, depth INTEGER, root TEXT, "
                   "attempt INTEGER, complete INTEGER, result TEXT, "
                   "PRIMARY KEY(fen, depth, root, attempt)) WITHOUT ROWID")
        db.execute("INSERT OR IGNORE INTO identity VALUES (1, ?)", (identity,))
        if db.execute("SELECT value FROM identity").fetchone()[0] != identity:
            raise ValueError("Checkpoint belongs to another cohort or engine")
    return db


def search(db, analyse, engine, items, pass_index):
    total = len(items)
    for index, (fen, depth, root, expected) in enumerate(items, 1):
        tries, complete = db.execute(
            "SELECT count(*), coalesce(max(complete), 0) FROM searches "
            "WHERE fen=? AND depth=? AND root=?", (fen, depth, root)
        ).fetchone()
        if complete or tries != pass_index:
            continue
        result = analyse(engine, fen, depth, [root] if root else [], len(expected), expected, 5)
        with db:
            db.execute("INSERT INTO searches VALUES (?, ?, ?, ?, ?, ?)", (
                fen, depth, root, tries + 1, result["complete_requested_evidence"],
                json.dumps(result, separators=(",", ":")),
            ))
        if index % 100 == 0:
            print(f"Search {index}/{total}", file=sys.stderr, flush=True)
        time.sleep(0.1)


def summarize(db, cohort):
    stats = {}
    complete = {
        (fen, depth, root) for fen, depth, root in
        db.execute("SELECT fen, depth, root FROM searches WHERE complete=1")
    }
    material = [card for card in cohort["cards"] if not card["mate"]]
    for depth in DEPTHS:
        completed = sum(all(
            (position["fen"], depth, root) in complete
            for position in card["positions"] for root in position["legal"]
        ) for card in material)
        attempts, seconds = db.execute(
            "SELECT count(*), coalesce(sum(json_extract(result, '$.wall_ms')), 0) / 1000.0 "
            "FROM searches WHERE depth=? AND root<>''", (depth,)
        ).fetchone()
        stats[depth] = {"material_cards": len(material), "complete": completed,
                        "search_attempts": attempts, "worker_seconds_before_reap": round(seconds, 3)}
    return {"cohort_size": len(cohort["cards"]), "exact_mate_cards": len(cohort["cards"]) - len(material),
            "independent": stats}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cohort", type=Path)
    parser.add_argument("evidence_zip", type=Path)
    parser.add_argument("engine", type=Path)
    parser.add_argument("checkpoint", type=Path)
    parser.add_argument("--summary-only", action="store_true")
    args = parser.parse_args()
    source = args.cohort.read_bytes()
    cohort = json.loads(source)
    if cohort["format"] != 1:
        parser.error("Unrecognized cohort format")
    engine = args.engine.resolve(strict=True)
    identity = json.dumps({
        "format": 1, "cohort": hashlib.sha256(source).hexdigest(),
        "engine": hashlib.sha256(engine.read_bytes()).hexdigest(), "probe": RUNNER_SHA,
        "depths": DEPTHS, "deadline_seconds": 5,
    }, sort_keys=True)
    checkpoint_lock = None
    if not args.summary_only:
        checkpoint_lock = args.checkpoint.with_suffix(args.checkpoint.suffix + ".lock").open("ab")
        try:
            fcntl.flock(checkpoint_lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            parser.error("A search runner already owns this checkpoint")
    if args.summary_only:
        db = sqlite3.connect(args.checkpoint.resolve().as_uri() + "?mode=ro", uri=True)
        if db.execute("SELECT value FROM identity").fetchone()[0] != identity:
            parser.error("Checkpoint belongs to another cohort or engine")
    else:
        db = open_checkpoint(args.checkpoint, identity)

    def pause(_number, _frame):
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, pause)
    try:
        if not args.summary_only:
            analyse = load_probe(args.evidence_zip)
            items = list(work_items(cohort))
            for pass_index in range(2):
                search(db, analyse, engine, items, pass_index)
    except KeyboardInterrupt:
        print("Paused. Completed searches are saved.", file=sys.stderr)
        return 130
    finally:
        print(json.dumps(summarize(db, cohort), indent=2))
        db.close()
        if checkpoint_lock is not None:
            checkpoint_lock.close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
