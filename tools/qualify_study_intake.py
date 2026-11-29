#!/usr/bin/env python3
"""Qualify saved day-opening intake and schema-28 request replay through packaged HTTP."""

from contextlib import closing, contextmanager
from datetime import date, timedelta
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
from tempfile import TemporaryDirectory
from uuid import uuid4

from qualify_game_ir import serve, sql, wait_until


def run(*args):
    result = subprocess.run(args, text=True, capture_output=True, timeout=120)
    assert result.returncode == 0, result.stderr


def seed(binary, database):
    for kind, fixture in (
        ("opening", {"name": "Intake fixture", "color": "white",
                     "route": {"fen": "", "moves": ["e2e4", "e7e5", "g1f3"]}}),
        ("tactic", {"name": "Intake tactic", "pgn": "1. d4 d5 1-0"}),
    ):
        content = database.with_suffix(".json")
        content.write_text(json.dumps(fixture))
        run(binary, "import-content", database, kind, content)
    sql(database, "UPDATE new_opening_settings SET opening_limit=0,tactic_limit=0,ordering='standard'")


@contextmanager
def ready(binary, database):
    with serve(binary, database, worker=False) as api:
        def counts():
            value = api("study/counts")
            return value if value and value["preparing"] is False else None
        yield api, wait_until(counts)


def request(counts, kind):
    return {"request": uuid4().hex, "dataset": counts["dataset"], "day": counts["day"],
            "kind": kind, "quantity": 1}


def add(api, command):
    assert wait_until(lambda: api("study/add-new", command)) == {"status": "pending"}
    def terminal():
        reply = api("study/add-new/" + command["request"])
        return reply if reply["status"] != "pending" else None
    reply = wait_until(terminal)
    assert api("study/add-new", command) == reply
    return reply


def regular(candidate, database, kind):
    seed(candidate, database)
    with ready(candidate, database) as (_, counts):
        assert counts["new"] == counts["reviews"] == 0
        day = counts["day"]
    sql(database, "UPDATE daily_clock SET cutover_day=?", (day,))
    with ready(candidate, database) as (api, counts):
        if kind == "tactic":
            api("settings/new-openings", {"paused": True, "ordering": "standard",
                                          "opening_limit": 0, "tactic_limit": 0})
            assert add(api, request(counts, "opening")) == {"status": "paused"}
        assert add(api, request(counts, kind)) == {"status": "added", "added": 1}
        next_card = wait_until(lambda: api("study/next", {"after": None}))
        assert next_card["kind"] == kind
    assert sql(database, "SELECT intake_state FROM daily_day WHERE day=?", (day,)) == [("regular",)]


def held(candidate, database):
    seed(candidate, database)
    sql(database, "UPDATE daily_clock SET cutover_day=?", (date.today().isoformat(),))
    with ready(candidate, database) as (_, counts):
        day = counts["day"]
    sql(database, "UPDATE daily_clock SET cutover_day=NULL")
    with ready(candidate, database) as (api, counts):
        for kind in ("opening", "tactic"):
            assert add(api, request(counts, kind)) == {"status": "unavailable"}
    assert sql(database, "SELECT intake_state FROM daily_day WHERE day=?", (day,)) == [("cutover_hold",)]


def legacy(candidate, predecessor, root):
    database = root / "held-legacy.sqlite3"
    seed(predecessor, database)
    with ready(predecessor, database) as (_, counts):
        day = counts["day"]
    sql(database, "UPDATE daily_clock SET cutover_day=?", (day,))
    for _ in range(2):
        run(candidate, "migrate-games", database)
    with ready(candidate, database) as (api, counts):
        assert add(api, request(counts, "opening")) == {"status": "unavailable"}
    assert sql(database, "SELECT intake_state FROM daily_day WHERE day=?", (day,)) == [("legacy_hold",)]

    database = root / "after-rollover.sqlite3"
    seed(predecessor, database)
    yesterday = (date.fromisoformat(day) - timedelta(days=1)).isoformat()
    sql(database, "INSERT INTO daily_day(day,cutoff,high_water,opening_limit,tactic_limit,mode) "
                  "VALUES (?,0,0,0,0,'standard')", (yesterday,))
    sql(database, "UPDATE daily_clock SET cutover_day=?,current_day=?", (yesterday, yesterday))
    run(candidate, "migrate-games", database)
    with ready(candidate, database) as (api, counts):
        assert counts["day"] == day
        assert add(api, request(counts, "opening")) == {"status": "added", "added": 1}
    assert sql(database, "SELECT intake_state FROM daily_day ORDER BY day") == [
        ("legacy_hold",), ("regular",)]


def replay(candidate, predecessor, snapshot, database):
    with closing(sqlite3.connect(snapshot.as_uri() + "?mode=ro", uri=True)) as original:
        assert original.execute("PRAGMA user_version").fetchone() == (28,)
        with closing(sqlite3.connect(database)) as copy:
            original.backup(copy)
    with ready(predecessor, database) as (api, counts):
        accepted = request(counts, "tactic")
        undelivered = request(counts, "tactic")
        saved = add(api, accepted)
        assert saved["status"] == "added"
    run(candidate, "migrate-games", database)
    with ready(candidate, database) as (api, counts):
        assert counts["day"] == accepted["day"] and counts["dataset"] == accepted["dataset"]
        before = sql(database, "SELECT tactic_extra FROM daily_day WHERE day=?", (counts["day"],))
        assert api("study/add-new", accepted) == saved
        assert sql(database, "SELECT tactic_extra FROM daily_day WHERE day=?", (counts["day"],)) == before
        assert add(api, undelivered) == {"status": "added", "added": 1}
        assert sql(database, "SELECT tactic_extra FROM daily_day WHERE day=?", (counts["day"],)) == [
            (before[0][0] + 1,)]
    for command in (accepted, undelivered):
        assert sql(database, "SELECT count(*) FROM study_add_new WHERE request=?", (command["request"],)) == [(1,)]


if __name__ == "__main__":
    candidate, predecessor, snapshot = (Path(arg).resolve(strict=True) for arg in sys.argv[1:])
    with TemporaryDirectory(prefix="ti-", dir="/tmp") as area:
        root = Path(area).resolve()
        for kind in ("opening", "tactic"):
            regular(candidate, root / f"{kind}.sqlite3", kind)
        held(candidate, root / "held.sqlite3")
        legacy(candidate, predecessor, root)
        replay(candidate, predecessor, snapshot, root / "predecessor.sqlite3")
    print("Packaged intake, pause, Next, migration, rollover and schema-28 exact request replay passed.")
