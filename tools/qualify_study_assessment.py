#!/usr/bin/env python3
"""Qualify Study surface ownership across the schema-27 cutover."""

from contextlib import closing
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import uuid

from opening_miss import ReplyError
from qualify_book_miss import server, sql, wait


def run(*args):
    return subprocess.run(args, check=True, capture_output=True, text=True, timeout=30)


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


def answer_for(database, issued):
    [(answers,)] = sql(database, """SELECT coalesce(a.issued_answers,c.answers)
        FROM attempts a JOIN cards c ON c.id=a.card_id WHERE a.id=?""", (issued["attempt"],))
    return {"dataset": issued["dataset"], "attempt": issued["attempt"], "played": json.loads(answers)[0]}


def wrong_surface(request):
    try:
        request()
    except ReplyError as error:
        assert error.status == 409 and error.code == "wrong_assessment_surface", error.response
    else:
        raise AssertionError("Study accepted an external assessment")


def study_state(database):
    return [sql(database, f"SELECT * FROM {table} ORDER BY 1")
            for table in ("attempts", "learning", "repeat_obligation", "deck")]


def refuse_mismatch(candidate, source, dest, mutation):
    with closing(sqlite3.connect(source.as_uri() + "?mode=ro", uri=True)) as db:
        with closing(sqlite3.connect(dest)) as copy:
            db.backup(copy)
            copy.execute(mutation)
            copy.commit()
    result = subprocess.run([candidate, "migrate-games", dest], timeout=30, capture_output=True, text=True)
    assert result.returncode != 0, result
    assert "Retained opening-miss receipt and attempt disagree" in result.stderr, result.stderr
    assert sql(dest, "PRAGMA user_version") == [(27,)]
    assert "assessment_kind" not in [column[1] for column in sql(dest, "PRAGMA table_info(attempts)")]


def main(candidate, predecessor):
    with tempfile.TemporaryDirectory(prefix="tempo-assessment-") as directory:
        root = Path(directory)
        database = root / "trial.sqlite3"
        opening = root / "opening.json"
        opening.write_text(json.dumps({
            "name": "Assessment fixture",
            "color": "black",
            "route": {"fen": "", "moves": ["e2e4", "e7e5", "g1f3", "b8c6"]},
        }))
        run(predecessor, "import-content", database, "opening", opening)
        with server(predecessor, database) as (tempo, _):
            first = wait(lambda: tempo.request("/api/study/next", {"after": None}), bool)
            dataset = first["dataset"]
            first_answer = answer_for(database, first)
            accepted = tempo.request("/api/study/answer", first_answer)
            assert accepted["rating"] == "Good", accepted
            [(card,)] = sql(database, "SELECT card_id FROM attempts WHERE id=?", (first["attempt"],))
            migrated = assessment(tempo, dataset, card)

        assert sql(database, "PRAGMA user_version") == [(27,)]
        refuse_mismatch(candidate, database, root / "missing-marker.sqlite3",
                        "UPDATE attempts SET result=NULL WHERE id IN (SELECT assessment FROM opening_miss_receipts)")
        refuse_mismatch(candidate, database, root / "missing-link.sqlite3",
                        "UPDATE opening_miss_receipts SET assessment=NULL")
        previous_receipts = sql(database, "SELECT * FROM opening_miss_receipts ORDER BY request")
        previous_attempts = sql(database, "SELECT id,card_id,submission,result,issued_answers FROM attempts ORDER BY id")
        for _ in range(2):
            run(candidate, "migrate-games", database)
            assert sql(database, "PRAGMA user_version") == [(28,)]
            assert sql(database, "SELECT * FROM opening_miss_receipts ORDER BY request") == previous_receipts
            assert sql(database, "SELECT id,card_id,submission,result,issued_answers FROM attempts ORDER BY id") == previous_attempts
            assert sql(database, "SELECT id FROM attempts WHERE assessment_kind='external_opening_miss'") == [(migrated,)]

        with server(candidate, database) as (tempo, _):
            created = assessment(tempo, dataset, card)
            next_input = {"after": first["attempt"], "dataset": dataset}
            second = wait(lambda: tempo.request("/api/study/next", next_input), bool)
            pending = answer_for(database, second)
            assert pending["attempt"] != first_answer["attempt"]

        # Simulate an inaccessible optional relation while leaving the retained
        # assessments and receipt bytes on the disposable database intact.
        with closing(sqlite3.connect(database)) as db:
            db.execute("ALTER TABLE opening_miss_receipts RENAME TO inaccessible_opening_miss_receipts")
            db.commit()
        with server(candidate, database) as (tempo, _):
            previous = study_state(database)
            for external in (migrated, created):
                forged = {**pending, "attempt": external}
                wrong_surface(lambda: tempo.request("/api/study/answer", forged))
                wrong_surface(lambda: tempo.request(f"/api/study/{external}/context"))
            assert tempo.request("/api/study/answer", first_answer) == accepted
            assert study_state(database) == previous
            result = tempo.request("/api/study/answer", pending)
            assert result["rating"] == "Good", result
            assert sql(database, "SELECT count(*) FROM attempts WHERE id=? AND result IS NOT NULL",
                       (pending["attempt"],)) == [(1,)]
            saved = study_state(database)
            assert tempo.request(f"/api/study/{pending['attempt']}/context") is not None
            assert tempo.request("/api/study/answer", pending) == result
            assert study_state(database) == saved
    print("Schema-27 assessment migration and Study Accept, context, and replay passed without opening-miss receipt access.")


if __name__ == "__main__":
    candidate, predecessor = (Path(value).resolve() for value in sys.argv[1:])
    main(candidate, predecessor)
