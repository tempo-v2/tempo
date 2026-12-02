"""Exercise required Study preparation after an optional forecast worker exits."""
import argparse
from datetime import date, timedelta
import fcntl
import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory

from qualify_game_ir import serve, sql, wait_until


INITIAL_FEN = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1"


def seed_predecessor(predecessor, database):
    opening = database.with_suffix(".json")
    opening.write_text(json.dumps({
        "name": "Fallback opening", "color": "white",
        "route": {"fen": "", "moves": ["e2e4"]},
    }))
    subprocess.run([predecessor, "import-content", database, "opening", opening],
                   check=True, capture_output=True, timeout=20)
    # Author two distinct, version-independent single-answer tactic fixtures.
    for card, title, answer in (("due", "Due tactic", "c2c4"), ("new", "New tactic", "d2d4")):
        sql(database, """INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                         VALUES (?,'tactic',?,'white',?,?,?)""",
            (card, title, INITIAL_FEN, card, json.dumps([answer])))
    sql(database, "INSERT INTO learning VALUES ('due',1,5,1,1)")
    sql(database, """UPDATE new_opening_settings
                     SET opening_limit=1,tactic_limit=1,ordering='maia'""")
    yesterday = (date.today() - timedelta(days=1)).isoformat()
    sql(database, """INSERT INTO daily_day(day,cutoff,high_water,opening_limit,tactic_limit,mode)
                     VALUES (?,0,0,1,1,'maia')""", (yesterday,))
    sql(database, "UPDATE daily_clock SET current_day=?", (yesterday,))
    return yesterday


def stop_forecast_worker(candidate, database):
    directory = database.with_suffix(".dq")
    directory.mkdir(mode=0o700)
    lock = directory / "worker.lock"
    with subprocess.Popen([candidate, "daily-queue-worker", directory],
                          stdout=subprocess.DEVNULL, stderr=subprocess.PIPE) as worker:
        def owns_lock():
            assert worker.poll() is None, worker.stderr.read().decode()
            if not lock.exists():
                return False
            with lock.open("rb") as guard:
                try:
                    fcntl.flock(guard, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    return True
            return False

        try:
            wait_until(owns_lock, timeout=3)
        finally:
            if worker.poll() is None:
                worker.terminate()
                worker.wait(timeout=5)


def qualify(candidate, predecessor, database):
    yesterday = seed_predecessor(predecessor, database)
    stop_forecast_worker(candidate, database)
    with serve(candidate, database, worker=False) as api:
        def fresh_counts():
            value = api("study/counts")
            if value and value["day"] > yesterday and not value["preparing"]:
                return value

        counts = wait_until(fresh_counts)
        assert (counts["reviews"], counts["new"], counts["opening_order"]) == (1, 2, "standard"), counts
        answers = {"Due tactic": "c2c4", "New tactic": "d2d4", "Fallback opening": "e2e4"}
        after = None
        for _ in range(3):
            issued = wait_until(lambda: api("study/next", {"dataset": counts["dataset"], "after": after}))
            title, dataset = issued["title"], issued["dataset"]
            answer = answers.pop(title)
            if issued["kind"] == "opening":
                run = issued["opening"]
                command = {"dataset": dataset, "run": run["run"], "revision": run["revision"],
                           "action": {"kind": "play", "movement": answer}}
                accepted = api("study/opening-line", command)
                finished = accepted["view"]["opening"]
                assert finished["phase"] == "complete" and finished["feedback"]["rating"] == "Good", accepted
                assert api("study/opening-line", command) == accepted
                api("study/opening-line", {**command, "revision": finished["revision"],
                                          "action": {"kind": "leave"}})
                after = None
            else:
                after = issued["attempt"]
                command = {"dataset": dataset, "attempt": after, "played": answer}
                accepted = api("study/answer", command)
                assert accepted["rating"] == "Good", accepted
                assert api("study/answer", command) == accepted
        assert not answers

        def empty():
            value = fresh_counts()
            return value and value["new"] == value["reviews"] == 0
        wait_until(empty)
        exhausted, = wait_until(lambda: (api("study/next", {"dataset": counts["dataset"], "after": after}),))
        assert exhausted is None, exhausted
    assert sql(database, "SELECT count(*) FROM attempts WHERE result IS NOT NULL") == [(3,)]
    assert sql(database, "SELECT mode, opening_order FROM daily_day WHERE day>?", (yesterday,)) == [
        ("maia", "standard")]
    print("Packaged rollover served one due review, one new tactic, and one fallback opening after the forecast worker exited.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("predecessor", type=Path)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="tempo-order-") as root:
        qualify(args.candidate.resolve(), args.predecessor.resolve(), Path(root).resolve() / "tempo.sqlite3")
