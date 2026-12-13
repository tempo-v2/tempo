#!/usr/bin/env python3
"""Run paired Stockfish searches over a fixed exported Tempo cohort.

Persistent writes are limited to the benchmark checkpoint and its lock. Stop with
Control-C or SIGTERM, then repeat the command to resume.
"""
import argparse
from contextlib import closing, nullcontext
import fcntl
import hashlib
import json
import os
import re
import selectors
from pathlib import Path
import signal
import sqlite3
import stat
import subprocess
import sys
import tempfile
import time

DEPTHS = (14, 16, 18)
SEARCH_SECONDS = 5
WRAPPER_SECONDS = 7
REAP_SECONDS = 2
MAX_COHORT_BYTES = 4 * 1024 * 1024
MAX_REPLY_BYTES = 512 * 1024
MAX_BINARY_BYTES = 256 * 1024 * 1024
MAX_CHECKPOINT_BYTES = 256 * 1024 * 1024
MAX_ROOTS = 256
MAX_VARIATION_PLIES = 256
MAX_BENCHMARK_ROOTS = 25_000
UCI_MOVE = re.compile(r"[a-h][1-8][a-h][1-8][nbrq]?")
IDENTITY_SQL = "CREATE TABLE identity (id INTEGER PRIMARY KEY CHECK(id=1), value TEXT)"
SEARCHES_SQL = (
    "CREATE TABLE searches (fen TEXT, depth INTEGER, root TEXT, "
    "attempt INTEGER, complete INTEGER, result TEXT, "
    "PRIMARY KEY(fen, depth, root, attempt)) WITHOUT ROWID"
)


def moves_valid(moves):
    return (
        isinstance(moves, list)
        and 0 < len(moves) <= MAX_ROOTS
        and all(isinstance(move, str) and UCI_MOVE.fullmatch(move) for move in moves)
        and len(moves) == len(set(moves))
    )


def load_cohort(path):
    fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as file:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            raise ValueError("Cohort must be a regular file")
        source = file.read(MAX_COHORT_BYTES + 1)
    if len(source) > MAX_COHORT_BYTES:
        raise ValueError("Cohort exceeds the 4 MiB input budget")
    cohort = json.loads(source)
    if not isinstance(cohort, dict) or cohort.get("format") != 2:
        raise ValueError("Expected a format 2 exported cohort")
    cards = cohort.get("cards")
    if not isinstance(cards, list) or not 0 < len(cards) <= 150:
        raise ValueError("Expected one to 150 exported cards")
    roots_by_fen = {}
    card_ids = set()
    for card in cards:
        if not isinstance(card, dict):
            raise ValueError("Malformed card in cohort")
        key = card.get("card")
        if not isinstance(key, str) or not 0 < len(key) <= 256 or key in card_ids:
            raise ValueError("Missing or duplicate card identity")
        card_ids.add(key)
        mate = card.get("mate")
        positions = card.get("positions")
        if type(mate) is not bool or not isinstance(positions, list) or len(positions) > 128:
            raise ValueError("Malformed card position list")
        if mate:
            if positions:
                raise ValueError("Mate cards use exact proofs only")
            continue
        if not positions:
            raise ValueError("Material card has no solver positions")
        root_count = 0
        position_fens = set()
        for position in positions:
            if not isinstance(position, dict):
                raise ValueError("Malformed solver position")
            fen, legal = position.get("fen"), position.get("legal")
            if (
                not isinstance(fen, str) or not fen.isascii()
                or not 0 < len(fen) <= 256 or any(ord(char) < 32 or ord(char) == 127 for char in fen)
                or fen in position_fens or not moves_valid(legal)
                or type(position.get("root")) is not bool
            ):
                raise ValueError("Malformed or duplicate solver position")
            position_fens.add(fen)
            root_count += position["root"]
            roots = frozenset(legal)
            if roots_by_fen.setdefault(fen, roots) != roots:
                raise ValueError("Mismatch between legal roots for shared position")
        if root_count != 1:
            raise ValueError("Material card must have exactly one solver root position")
    if sum(map(len, roots_by_fen.values())) > MAX_BENCHMARK_ROOTS:
        raise ValueError("Cohort exceeds the root work budget")
    return cohort, hashlib.sha256(source).hexdigest()


def binary_pin(path, copied_path=None):
    path = path.resolve(strict=True)
    descriptor = os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
    with os.fdopen(descriptor, "rb") as source:
        info = os.fstat(descriptor)
        if not stat.S_ISREG(info.st_mode) or not info.st_mode & 0o111:
            raise ValueError(f"Not an executable file: {path}")
        if not 0 < info.st_size <= MAX_BINARY_BYTES:
            raise ValueError(f"Executable exceeds the fingerprint budget: {path}")

        digest = hashlib.sha256()
        remaining = MAX_BINARY_BYTES
        with copied_path.open("xb") if copied_path is not None else nullcontext() as copy:
            while chunk := source.read(min(1024 * 1024, remaining + 1)):
                remaining -= len(chunk)
                if remaining < 0:
                    raise ValueError(f"Executable exceeds the fingerprint budget: {path}")
                if copy is not None:
                    copy.write(chunk)
                digest.update(chunk)
        if remaining == MAX_BINARY_BYTES:
            raise ValueError(f"Executable became empty while being pinned: {path}")
        if copied_path is not None:
            copied_path.chmod(0o500)
            return copied_path, digest.hexdigest()
        return path, digest.hexdigest()


def native_score_valid(score):
    if not isinstance(score, dict):
        return False
    if score.get("kind") == "centipawns":
        return (
            score.keys() == {"kind", "white"}
            and type(score["white"]) is int
            and -(2 ** 31) <= score["white"] < 2 ** 31
        )
    if score.get("kind") == "mate":
        return (
            score.keys() == {"kind", "winner", "moves"}
            and score["winner"] in ("white", "black")
            and type(score["moves"]) is int
            and 0 < score["moves"] <= 2 ** 31
        )
    return False


def native_line_valid(line):
    if not isinstance(line, dict) or line.keys() != {"first_move", "variation", "score"}:
        return False
    variation = line["variation"]
    return (
        isinstance(variation, list)
        and 0 < len(variation) <= MAX_VARIATION_PLIES
        and all(
            isinstance(move, str) and UCI_MOVE.fullmatch(move) and move[:2] != move[2:4]
            for move in variation
        )
        and line["first_move"] == variation[0]
        and native_score_valid(line["score"])
    )


def validate_native_frame(frame, depth, expected):
    engine = frame.get("engine")
    if (
        frame.keys() != {"status", "engine", "depth", "lines"}
        or not isinstance(engine, str)
        or not engine.startswith("Stockfish ")
        or not engine.isprintable()
        or not 0 < len(engine.removeprefix("Stockfish ").encode()) <= 128
        or type(frame["depth"]) is not int
        or frame["depth"] != depth
    ):
        raise ValueError("Native analysis returned mismatched engine identity or depth")
    lines = frame["lines"]
    if not isinstance(lines, list) or not all(map(native_line_valid, lines)):
        raise ValueError("Native analysis returned malformed scores or variations")
    expected_roots = set(expected)
    if len(lines) != len(expected_roots) or {line["first_move"] for line in lines} != expected_roots:
        raise ValueError("Native analysis returned mismatched root coverage")


def native_analysis(analyzer, engine, fen, depth, root, expected):
    request = json.dumps({
        "fen": fen,
        "options": {
            "depth": depth,
            "coverage": {"kind": "moves", "moves": [root]} if root else {"kind": "all"},
        },
    }).encode()
    if len(request) > 1024:
        raise ValueError("Analysis request exceeds benchmark budget")
    start = time.monotonic()
    deadline = start + WRAPPER_SECONDS
    reply = bytearray()
    # The small finite request is written before spawning, so no pipe write can
    # wait on the analyzer. The wrapper starts Stockfish in this process group.
    with tempfile.TemporaryFile() as stdin:
        stdin.write(request)
        stdin.seek(0)
        child = subprocess.Popen(
            [analyzer, engine], stdin=stdin, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, start_new_session=True,
        )
        try:
            with selectors.DefaultSelector() as selector:
                selector.register(child.stdout, selectors.EVENT_READ)
                while True:
                    remaining = deadline - time.monotonic()
                    if remaining <= 0 or not selector.select(remaining):
                        raise TimeoutError("Native analyzer exceeded wrapper deadline")
                    chunk = os.read(child.stdout.fileno(), min(8192, MAX_REPLY_BYTES + 1 - len(reply)))
                    if not chunk:
                        break
                    reply.extend(chunk)
                    if len(reply) > MAX_REPLY_BYTES:
                        raise ValueError("Native analyzer exceeded benchmark response budget")
            child.wait(timeout=max(0, deadline - time.monotonic()))
        except BaseException:
            try:
                os.killpg(child.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            child.wait(timeout=REAP_SECONDS)
            raise
        finally:
            child.stdout.close()

    frame = json.loads(reply)
    if not isinstance(frame, dict):
        raise ValueError("Native analyzer returned a malformed frame")
    complete = False
    if child.returncode == 0 and frame.get("status") == "evaluated":
        validate_native_frame(frame, depth, expected)
        complete = True
    elif child.returncode != 1 or frame.get("status") != "error":
        raise ValueError("Unexpected native analyzer exit or response")
    return {
        "complete_requested_evidence": complete,
        "wall_ms": (time.monotonic() - start) * 1000,
        "analysis": frame,
    }


def mate_verified(card):
    return card.get("mate_verified") is True and isinstance(card.get("mate_proof"), dict)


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


def check_regular(path):
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
        raise ValueError("Benchmark paths must be regular files without aliases")
    if info.st_size > MAX_CHECKPOINT_BYTES:
        raise ValueError("Checkpoint exceeds the 256 MiB file budget")
    return info.st_dev, info.st_ino


def checkpoint_uri(path, mode):
    return path.as_uri() + "?mode=" + mode


def verify_schema(db, identity):
    tables = db.execute("SELECT sql FROM sqlite_schema ORDER BY name LIMIT 3").fetchall()
    if tables != [(IDENTITY_SQL,), (SEARCHES_SQL,)]:
        raise ValueError("Path does not contain a benchmark checkpoint schema")
    if db.execute("SELECT value FROM identity WHERE id=1").fetchone() != (identity,):
        raise ValueError("Checkpoint belongs to another cohort, analyzer, engine, or policy")


def validate_existing(path, identity):
    try:
        signature = check_regular(path)
    except FileNotFoundError:
        return None
    # New checkpoints use rollback-journal mode. This inspection cannot recover
    # a journal or write sidecars to a non-benchmark database.
    with closing(sqlite3.connect(checkpoint_uri(path, "ro") + "&immutable=1", uri=True)) as db:
        verify_schema(db, identity)
    if check_regular(path) != signature:
        raise ValueError("Checkpoint path changed during validation")
    return signature


def open_checkpoint(path, identity, summary_only):
    initial = validate_existing(path, identity)
    if summary_only:
        if initial is None:
            raise ValueError("Checkpoint does not exist")
        db = sqlite3.connect(checkpoint_uri(path, "ro"), uri=True)
        try:
            db.execute("BEGIN")
            verify_schema(db, identity)
            if check_regular(path) != initial:
                raise ValueError("Checkpoint path changed during summary")
            return db, None
        except BaseException:
            db.close()
            raise

    lock_path = path.with_suffix(path.suffix + ".lock")
    lock_fd = os.open(lock_path, os.O_CREAT | os.O_NOFOLLOW | os.O_WRONLY | os.O_NONBLOCK, 0o600)
    db = None
    try:
        info = os.fstat(lock_fd)
        if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
            raise ValueError("Benchmark lock must be a regular file without aliases")
        try:
            fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise ValueError("A search runner already owns this checkpoint") from None
        if validate_existing(path, identity) != initial:
            raise ValueError("Checkpoint path changed before acquisition")
        if initial is None:
            fd = os.open(path, os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_WRONLY, 0o600)
            os.close(fd)
            initial = check_regular(path)
            db = sqlite3.connect(checkpoint_uri(path, "rw"), uri=True)
            with db:
                db.execute("BEGIN IMMEDIATE")
                db.execute(IDENTITY_SQL)
                db.execute(SEARCHES_SQL)
                db.execute("INSERT INTO identity VALUES (1, ?)", (identity,))
        else:
            db = sqlite3.connect(checkpoint_uri(path, "rw"), uri=True)
        if check_regular(path) != initial:
            raise ValueError("Checkpoint path changed during acquisition")
        verify_schema(db, identity)
        page_size = db.execute("PRAGMA page_size").fetchone()[0]
        max_pages = MAX_CHECKPOINT_BYTES // page_size
        if db.execute(f"PRAGMA max_page_count={max_pages}").fetchone()[0] != max_pages:
            raise ValueError("Could not impose the checkpoint file budget")
        return db, lock_fd
    except BaseException:
        if db is not None:
            db.close()
        os.close(lock_fd)
        raise


def search(db, analyzer, engine, items, pass_index, paused):
    total = len(items)
    for index, (fen, depth, root, expected) in enumerate(items, 1):
        if paused():
            return
        tries, complete = db.execute(
            "SELECT count(*), coalesce(max(complete), 0) FROM searches "
            "WHERE fen=? AND depth=? AND root=?", (fen, depth, root)
        ).fetchone()
        if complete or tries != pass_index:
            continue
        result = native_analysis(analyzer, engine, fen, depth, root, expected)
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
                        "search_attempts": attempts, "worker_seconds_through_reap": round(seconds, 3)}
    mates = [card for card in cohort["cards"] if card["mate"]]
    verified = sum(map(mate_verified, mates))
    return {
        "report_kind": "preliminary_search_coverage",
        "cohort_size": len(cohort["cards"]),
        "exact_mate_cards": verified,
        "unverified_mate_cards": len(mates) - verified,
        "independent": stats,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cohort", type=Path)
    parser.add_argument("analyzer", type=Path)
    parser.add_argument("engine", type=Path)
    parser.add_argument("checkpoint", type=Path)
    parser.add_argument("--summary-only", action="store_true")
    args = parser.parse_args()
    copies = nullcontext() if args.summary_only else tempfile.TemporaryDirectory(prefix="tempo-depth-")
    with copies as directory:
        return run(args, parser, Path(directory) if directory is not None else None)


def run(args, parser, directory):
    try:
        cohort, cohort_sha = load_cohort(args.cohort)
        analyzer, analyzer_sha = binary_pin(args.analyzer, directory / "analyzer" if directory else None)
        engine, engine_sha = binary_pin(args.engine, directory / "stockfish" if directory else None)
        checkpoint = args.checkpoint.parent.resolve(strict=True) / args.checkpoint.name
        identity = json.dumps({
            "format": 4, "cohort": cohort_sha, "engine": engine_sha, "analyzer": analyzer_sha,
            "depths": DEPTHS, "deadline_seconds": SEARCH_SECONDS,
            "wrapper_seconds": WRAPPER_SECONDS, "reap_seconds": REAP_SECONDS,
        }, sort_keys=True)
        db, lock_fd = open_checkpoint(checkpoint, identity, args.summary_only)
    except (OSError, ValueError, sqlite3.Error) as error:
        parser.error(str(error))
    pause_requested = False

    def pause(_number, _frame):
        nonlocal pause_requested
        pause_requested = True

    signal.signal(signal.SIGTERM, pause)
    signal.signal(signal.SIGINT, pause)
    try:
        if not args.summary_only:
            items = list(work_items(cohort))
            for pass_index in range(2):
                search(db, analyzer, engine, items, pass_index, lambda: pause_requested)
                if pause_requested:
                    print("Paused. Completed searches are saved.", file=sys.stderr)
                    return 130
    finally:
        try:
            print(json.dumps(summarize(db, cohort), indent=2))
        finally:
            db.close()
            if lock_fd is not None:
                os.close(lock_fd)
    return 0


if __name__ == "__main__":
    sys.exit(main())
