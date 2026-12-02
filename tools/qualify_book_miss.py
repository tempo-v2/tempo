#!/usr/bin/env python3
"""Exercise the packaged opening-book workflow with disposable archived games."""

import datetime as dt
from contextlib import closing, contextmanager
import json
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time

from opening_miss import ClientError, LocalTempo, ReplyError, backfill_status
from qualify_game_ir import assert_clean_exit


@contextmanager
def server(binary, database):
    with closing(socket.socket()) as port:
        port.bind(("127.0.0.1", 0))
        number = port.getsockname()[1]
    address = f"http://127.0.0.1:{number}"
    with tempfile.TemporaryFile(mode="w+") as output, tempfile.TemporaryFile(mode="w+") as log:
        process = subprocess.Popen([binary, "serve", database, str(number)], stdout=output, stderr=log)
        try:
            tempo = LocalTempo(address)
            wait(lambda: tempo.request("/api/study/counts"), lambda x: not x["preparing"])
            yield tempo, address
        finally:
            running = process.poll() is None
            if running:
                process.terminate()
            try:
                process.wait(timeout=8)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=5)
                raise
            log.seek(0)
            diagnostics = log.read()
            assert running, ("server exited before the requested stop", process.returncode, diagnostics)
            output.seek(0)
            assert_clean_exit(process.returncode, diagnostics, output.read())


def wait(read, expected, seconds=20):
    until = time.monotonic() + seconds
    last = None
    while time.monotonic() < until:
        try:
            last = read()
            if expected(last):
                return last
        except (ClientError, TypeError):
            pass
        time.sleep(0.1)
    raise AssertionError(f"Fixture timed out. Last value: {last}")


def sql(database, query, parameters=()):
    with closing(sqlite3.connect(database.as_uri() + "?mode=ro", uri=True)) as db:
        return db.execute(query, parameters).fetchall()


def queue_upload(tempo, pgn):
    for attempt in range(8):
        try:
            return tempo.request("/api/games/uploads", {"username": "Learner", "pgn": pgn})["id"]
        except ReplyError as error:
            if error.status != 503 or attempt == 7:
                raise
            time.sleep(0.2)


def upload(tempo, database, name, date, moves, utc=None):
    chronology = ""
    if utc:
        chronology = f'[UTCDate "{utc:%Y.%m.%d}"]\n[UTCTime "{utc:%H:%M:%S}"]\n'

    pgn = (f'[Event "Fixture"]\n[Site "?"]\n[Date "{date}"]\n'
           f'{chronology}[White "{name}"]\n[Black "Learner"]\n[Result "1-0"]\n\n{moves} 1-0\n')
    job = queue_upload(tempo, pgn)
    wait(lambda: sql(database, "SELECT status FROM jobs WHERE id=?", (job,)),
         lambda status: status == [("done",)])
    return pgn


def entry(status, cohort, result):
    return status.get("counts", {}).get(cohort, {}).get(result, 0)


def cli(address, *args):
    client = Path(__file__).with_name("opening_miss.py")
    run = subprocess.run([sys.executable, client, "--url", address, "backfill", *args],
                         capture_output=True, text=True, timeout=100)
    if run.returncode:
        raise AssertionError(run.stderr + run.stdout)
    return json.loads(run.stdout)


def finish_opening(tempo, issued, known_moves, expected_target, cue_day=None, database=None):
    """Complete one contextual fixture through its public progression protocol."""
    view = issued
    for _ in range(4 * len(known_moves) + 2):
        assert view["kind"] == "opening" and view["activity_mode"] == "opening_line", view
        line = view["opening"]
        phase = line["phase"]
        if cue_day:
            from urllib.parse import urlencode
            from urllib.request import urlopen
            step = urlencode(dict(dataset=view["dataset"], run=line["run"], revision=line["revision"]))
            def read_cue():
                with urlopen(tempo.base + "/api/study/game-departure?" + step, timeout=3) as response:
                    return json.load(response)
            cue = read_cue()
            disclosed = line["role"] == "teach" or phase in ("complete", "accepted", "correction")
            expected = {"day": cue_day, "movement": "g8f6"} if disclosed and line["index"] == 1 else None
            assert cue == expected, (line, cue, expected)
            if expected and phase == "prompt":
                # Poison only the disposable evidence basis. A current card and
                # unchanged move must never authorize a stale whole-book verdict.
                with closing(sqlite3.connect(database)) as db:
                    db.execute("UPDATE book_miss_item SET verified_book=-verified_book-1 WHERE verified_book IS NOT NULL")
                    db.commit()
                    assert read_cue() is None, "stale book evidence disclosed"
                    db.execute("UPDATE book_miss_item SET verified_book=-verified_book-1 WHERE verified_book<0")
                    db.commit()
                assert read_cue() == expected
        if phase == "prompt":
            role = line["role"]
            if role in ("replay", "show"):
                action = {"kind": "replay"}
            else:
                assert role in ("teach", "scheduled", "recall"), line
                movement = line["guide"] if role == "teach" else known_moves[line["index"]]
                if line["index"] + 1 == line["prompts"]:
                    assert movement == expected_target, view
                action = {"kind": "play", "movement": movement}
        elif phase == "accepted":
            action = {"kind": "advance"}
        elif phase == "complete":
            assert line["feedback"]["rating"] == "Good", view
            assert line["feedback"]["moves"] == [expected_target], view
            action = {"kind": "leave"}
        else:
            raise AssertionError(f"Unexpected fixture progression: {view}")
        command = {"dataset": view["dataset"], "run": line["run"],
                   "revision": line["revision"], "action": action}
        receipt = tempo.request("/api/study/opening-line", command)
        assert all(receipt[key] == value for key, value in command.items()), receipt
        if phase == "complete":
            assert receipt["view"] is None, receipt
            return view
        view = receipt["view"]
    raise AssertionError("Contextual fixture did not complete within its route budget")


def main(binary):
    os.environ["TZ"] = "America/New_York"
    time.tzset()
    with tempfile.TemporaryDirectory(prefix="tempo-book-miss-") as folder:
        database = Path(folder) / "trial.sqlite3"
        today = dt.date.today()
        date = lambda delta: (today - dt.timedelta(days=delta)).strftime("%Y.%m.%d")
        with server(binary, database) as (tempo, address):
            for name, moves in [
                ("Open Games", ["e2e4", "e7e5", "g1f3", "b8c6"]),
                ("Caro Kann", ["e2e4", "c7c6", "d2d4", "d7d5"]),
            ]:
                tempo.request("/api/openings", {"name": name, "color": "black",
                                                 "route": {"fen": "", "moves": moves}})
            # A 01:00 UTC game falls on the previous local recovery day.
            # Its Study disclosure must quote the date recorded in the PGN.
            source_time = dt.datetime.combine(today - dt.timedelta(days=28), dt.time(1), dt.timezone.utc)
            upload(tempo, database, "Unique", date(29), "1. e4 e5 2. Nf3 Nf6", utc=source_time)
            upload(tempo, database, "Ambiguous", date(1), "1. e4 c5")
            upload(tempo, database, "Followed", date(2), "1. e4 c6 2. d4 d5")
            upload(tempo, database, "Old", date(30), "1. e4 e5 2. Nf3 Nf6")
            upload(tempo, database, "Unknown", "????.??.??", "1. e4 e5 2. Nf3 Nf6")
            # Recovery's chronology can use the PGN date without decoding
            # an archive round that only matters to occurrence matching.
            with closing(sqlite3.connect(database)) as fixture, fixture:
                fixture.execute("UPDATE games SET occurrence=json_set(occurrence,'$[3]',7) WHERE white='Ambiguous'")
            prepared = cli(address, "prepare")
            assert prepared["state"] == "ready", prepared
            assert prepared["unknown_date"] == prepared["outside_window"] == 1, prepared
            assert prepared["automatic_enabled"] is False
            for result in ("selected_introduction", "ambiguous_departure", "followed_book"):
                assert entry(prepared, "backfill", result) == 1, prepared
            assert sql(database, "SELECT count(*) FROM opening_miss_receipts") == [(0,)]
            time.sleep(1.05)
            upload(tempo, database, "Crossing", date(0), "1. e4 c6 2. d4 Nf6", utc=dt.datetime.now(dt.timezone.utc))
            upload(tempo, database, "Indeterminate", date(0), "1. e4 c6 2. d4 Nf6")
            assert sql(database, "SELECT count(*) FROM learning") == [(0,)]

        with server(binary, database) as (tempo, address):
            dataset = tempo.dataset()
            run = prepared["run"]
            done = cli(address, "apply", run, "--enable-future")
            assert done["state"] == "done" and done["automatic_enabled"], done
            reader = lambda: backfill_status(tempo, dataset)
            wait(reader, lambda x: entry(x, "future", "introduction_priority") == 1)
            wait(reader, lambda x: entry(x, "future", "indeterminate_activation_day") == 1)
            assert sql(database, "SELECT count(*) FROM opening_miss_receipts") == [(2,)]
            assert sql(database, "SELECT count(*) FROM learning") == [(0,)]
            assert cli(address, "prepare")["run"] == run
            assert cli(address, "apply", run)["state"] == "done"

            known_moves = ("e7e5", "b8c6")
            for move in known_moves:
                issued = wait(lambda: tempo.request("/api/study/next", {"after": None, "dataset": dataset}), bool)
                finish_opening(tempo, issued, known_moves, move, source_time.date().isoformat(), database)

            tempo.request("/api/settings/book-misses", {"dataset": dataset, "enabled": False})
            pgn = upload(tempo, database, "WhilePaused", date(0), "1. e4 e5 2. Nf3 Nf6", utc=dt.datetime.now(dt.timezone.utc))
            assert sql(database, "SELECT count(*) FROM opening_miss_receipts") == [(2,)]

        with server(binary, database) as (tempo, _):
            assert tempo.request("/api/settings/book-misses")["enabled"] is False
            assert sql(database, "SELECT count(*) FROM opening_miss_receipts") == [(2,)]
            tempo.request("/api/settings/book-misses", {"dataset": dataset, "enabled": True})
            again = wait(lambda: backfill_status(tempo, dataset), lambda x: entry(x, "future", "again") == 1)
            assert entry(again, "backfill", "introduction_priority") == 1, again
            ids = sql(database, "SELECT game_id FROM book_miss_item WHERE result='again'")
            assert len(ids) == 1
            duplicate = queue_upload(tempo, pgn)
            wait(lambda: sql(database, "SELECT status FROM jobs WHERE id=?", (duplicate,)),
                 lambda status: status == [("done",)])
            upload(tempo, database, "LaterOld", date(10), "1. e4 c6 2. d4 Nf6")
            wait(lambda: backfill_status(tempo, dataset), lambda x: entry(x, "future", "outside_window") == 1)
            assert sql(database, "SELECT count(*) FROM opening_miss_receipts") == [(3,)]
            assert sql(database, "SELECT count(*),count(DISTINCT game) FROM verified_game_departure") == [(3, 3)]
            tempo.request("/api/settings/book-misses", {"dataset": dataset, "enabled": False})
            history = lambda: [sql(database, "SELECT * FROM " + table) for table in
                               ("learning", "attempts", "opening_miss_receipts")]
            before = history()
            current = lambda: sql(database, """SELECT played FROM verified_game_departure
                    WHERE book=(SELECT authoring FROM daily_clock) ORDER BY played""")
            # The verifier needs the learner side and mainline. An unrelated
            # outcome must not block the cue for this or later evaluated rows.
            with closing(sqlite3.connect(database)) as fixture, fixture:
                fixture.execute("PRAGMA ignore_check_constraints=ON")
                fixture.execute("UPDATE games SET outcome='corrupt' WHERE white='Unique'")
                fixture.execute("UPDATE games SET occurrence=json_set(occurrence,'$[3]',7) WHERE white='Unique'")
                fixture.execute("UPDATE games SET outcome='0-1' WHERE white='Crossing'")
                fixture.execute("""UPDATE book_miss_item SET result='unknown_legacy_label'
                    WHERE game_id=(SELECT id FROM games WHERE white='LaterOld')""")
            # This introduces another black reply on the path of both ...Nf6
            # departures. The unrelated Caro-Kann cue must return after refresh.
            tempo.request("/api/openings", {"name": "Petrov", "color": "black",
                "route": {"fen": "", "moves": ["e2e4", "e7e5", "g1f3", "g8f6"]}})
            wait(current, lambda rows: rows == [("g8f6",)])
            assert history() == before, "Cue refresh wrote Learning, attempts or opening miss receipts"

    print("Book-miss CLI, date window, restart, contextual Study introduction, future Again, disable, and duplicate import passed.")


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
