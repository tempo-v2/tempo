#!/usr/bin/env python3
"""Check current Study assessment ownership using a disposable opening fixture."""

from contextlib import closing
from copy import deepcopy
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import uuid

from opening_miss import ReplyError
from qualify_book_miss import finish_opening, server, sql, wait


def assessment(tempo, dataset, card):
    preview = tempo.request("/api/openings/misses/preview", {
        "dataset": dataset,
        "card_id": card,
        "request_id": str(uuid.uuid4()),
        "source": {"kind": "manual", "event_id": str(uuid.uuid4())},
    })
    receipt = tempo.request("/api/openings/misses", preview["command"])["receipt"]
    assert receipt["learning_effect"] == "again", receipt
    return receipt["assessment_id"]


def wrong_surface(request):
    try:
        request()
    except ReplyError as error:
        assert error.status == 409 and error.code == "wrong_assessment_surface", error.response
    else:
        raise AssertionError("Study accepted an external assessment")


def study_state(database):
    return [sql(database, f"SELECT * FROM {table} ORDER BY 1") for table in (
        "attempts", "learning", "queue_pending", "queue_issued", "opening_session_run",
        "opening_session_receipt", "opening_session_current", "opening_session_coverage",
    )]


def opening_command(view, action):
    line = view["opening"]
    return {"dataset": view["dataset"], "run": line["run"],
            "revision": line["revision"], "action": action}


def main(candidate):
    with tempfile.TemporaryDirectory(prefix="tempo-assessment-") as directory:
        root = Path(directory)
        database = root / "trial.sqlite3"
        opening = root / "opening.json"
        moves = ["e2e4", "e7e5", "g1f3", "b8c6"]
        opening.write_text(json.dumps({
            "name": "Assessment fixture",
            "color": "black",
            "route": {"fen": "", "moves": moves},
        }))
        subprocess.run([candidate, "import-content", database, "opening", opening],
                       check=True, capture_output=True, text=True, timeout=30)
        known_moves = ("e7e5", "b8c6")
        with server(candidate, database) as (tempo, _):
            first = wait(lambda: tempo.request("/api/study/next", {"after": None}), bool)
            assert first["activity_mode"] == "opening_line", first
            assert first["opening"]["guide"] == known_moves[0], first
            dataset = first["dataset"]
            first_command = opening_command(first, {"kind": "play", "movement": known_moves[0]})
            accepted = tempo.request("/api/study/opening-line", first_command)
            complete = accepted["view"]
            assert complete["opening"]["phase"] == "complete", accepted
            assert complete["opening"]["feedback"]["rating"] == "Good", accepted
            tempo.request("/api/study/opening-line", opening_command(complete, {"kind": "leave"}))
            [(card,)] = sql(database, "SELECT card_id FROM attempts WHERE id=?",
                            (complete["opening"]["assessment"],))
            external = [assessment(tempo, dataset, card), assessment(tempo, dataset, card)]
            second = wait(lambda: tempo.request("/api/study/next", {"after": None, "dataset": dataset}), bool)
            assert second["activity_mode"] == "opening_line", second
            assert second["opening"]["run"] != first["opening"]["run"], second
            assert second["opening"]["arrival"] == {
                "fen": "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1",
                "moves": moves[:1],
            }, second
            settled_second = deepcopy(second)
            del settled_second["opening"]["arrival"]
            [(target_attempt,)] = sql(database, "SELECT attempt FROM opening_session_run WHERE id=?",
                                      (second["opening"]["run"],))

        # The current exercise and its receipts must not consult this optional
        # source's retained relation during acceptance or receipt replay.
        with closing(sqlite3.connect(database)) as db:
            db.execute("ALTER TABLE opening_miss_receipts RENAME TO inaccessible_opening_miss_receipts")
            db.commit()
        with server(candidate, database) as (tempo, _):
            previous = study_state(database)
            for attempt in external:
                forged = {"dataset": dataset, "attempt": attempt, "played": None}
                wrong_surface(lambda: tempo.request("/api/study/answer", forged))
            assert tempo.request("/api/study/opening-line", first_command) == accepted
            assert tempo.request("/api/study") == settled_second
            assert study_state(database) == previous

            target = known_moves[second["opening"]["prompts"] - 1]
            completed = finish_opening(tempo, second, known_moves, target)
            assert sql(database, "SELECT count(*) FROM attempts WHERE id=? AND result IS NOT NULL",
                       (target_attempt,)) == [(1,)]
            saved = study_state(database)
            final_command = opening_command(completed, {"kind": "play", "movement": target})
            final_command["revision"] -= 1
            receipt = tempo.request("/api/study/opening-line", final_command)
            assert receipt["view"] == completed, receipt
            assert study_state(database) == saved
    print("Current Study rejected external assessment identities and accepted/replayed contextual commands without the optional miss-receipt relation.")


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
