"""Qualify packaged Study preparation and independent optional sources."""
import argparse
from contextlib import closing
from datetime import date, timedelta
import fcntl
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from http.client import HTTPConnection
import json
from pathlib import Path
import sqlite3
import subprocess
from tempfile import TemporaryDirectory
from threading import Event, Thread
from urllib.request import urlopen

from qualify_game_ir import pgn, serve, sql, unused_port, wait_until


INITIAL_FEN = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1"


def seed_fixture(candidate, database, predecessor=None):
    opening = database.with_suffix(".json")
    opening.write_text(json.dumps({
        "name": "Fallback opening", "color": "white",
        "route": {"fen": "", "moves": ["e2e4"]},
    }))
    binary = predecessor if predecessor is not None else candidate
    subprocess.run([binary, "import-content", database, "opening", opening],
                   check=True, capture_output=True, timeout=20)
    (schema,), = sql(database, "PRAGMA user_version")
    if predecessor is None:
        assert schema >= 45, f"Expected the prepared-order schema, observed {schema}"
    else:
        assert schema == 44, f"Expected the released schema-44 predecessor, observed {schema}"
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


def migrate(candidate, database):
    subprocess.run([candidate, "migrate-games", database], check=True, timeout=20)
    (schema,), = sql(database, "PRAGMA user_version")
    assert schema >= 45, f"Expected migration to the prepared-order schema, observed {schema}"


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
            running = worker.poll() is None
            if running:
                worker.terminate()
            try:
                _, errors = worker.communicate(timeout=5)
            except subprocess.TimeoutExpired:
                worker.kill()
                worker.wait(timeout=5)
                raise
            assert running and worker.returncode == 0 and b"panicked at " not in errors, (
                worker.returncode, errors)


def qualify_preparation_shutdown(candidate, database):
    opening = database.with_suffix(".json")
    opening.write_text(json.dumps({"name": "Seed", "color": "white",
                                  "route": {"fen": "", "moves": ["e2e4"]}}))
    subprocess.run([candidate, "import-content", database, "opening", opening],
                   check=True, capture_output=True, timeout=20)
    # A rollback-journal reader allows BEGIN IMMEDIATE, then holds the
    # already claimed seed transaction at COMMIT until we release it.
    with closing(sqlite3.connect(database, timeout=0)) as reader, closing(
        sqlite3.connect(database, timeout=0)
    ) as probe:
        assert reader.execute("PRAGMA journal_mode=DELETE").fetchone() == ("delete",)
        reader.execute("UPDATE prepared_queue_state SET ready=0,cursor=''")
        reader.commit()
        reader.execute("BEGIN")
        assert reader.execute("SELECT ready FROM prepared_queue_state").fetchone() == (0,)

        def writer_claimed():
            try:
                probe.execute("BEGIN IMMEDIATE")
            except sqlite3.OperationalError as error:
                if error.sqlite_errorcode == sqlite3.SQLITE_BUSY:
                    return True
                raise
            probe.rollback()
            return False

        port = unused_port()
        def healthy():
            with urlopen(f"http://127.0.0.1:{port}/api/health", timeout=1) as response:
                return json.load(response)["status"] == "ready"

        with subprocess.Popen([candidate, "serve", database, str(port), "--no-worker"],
                              stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True) as service:
            try:
                wait_until(healthy, timeout=5)
                wait_until(writer_claimed, timeout=5)
                service.terminate()
                try:
                    service.wait(timeout=0.25)
                except subprocess.TimeoutExpired:
                    pass
                else:
                    raise AssertionError("service exited with the claimed Study seed still blocked")
                reader.rollback()
                _, errors = service.communicate(timeout=8)
                assert service.returncode == 0 and "panicked" not in errors, errors
            finally:
                reader.rollback()
                if service.poll() is None:
                    service.kill()
                    service.wait(timeout=5)
        assert reader.execute("SELECT ready FROM prepared_queue_state").fetchone() == (1,)
    print("Graceful stop drained the claimed Study seed before process exit.")


def qualify_rollover(candidate, database, predecessor):
    yesterday = seed_fixture(candidate, database, predecessor)
    stop_forecast_worker(candidate, database)
    if predecessor is not None:
        migrate(candidate, database)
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


def qualify_predecessor_answers(candidate, predecessor, database):
    seed_fixture(candidate, database, predecessor)
    sql(database, "UPDATE new_opening_settings SET opening_limit=0")
    port = unused_port()

    def next_intent(api, dataset, after):
        issued = wait_until(lambda: api("study/next", {"dataset": dataset, "after": after}))
        answers = {"Due tactic": "c2c4", "New tactic": "d2d4"}
        return {"attempt": issued["attempt"], "dataset": dataset, "played": answers[issued["title"]]}

    def effects():
        return {
            "learning": sql(database, "SELECT * FROM learning ORDER BY card_id"),
            "accepted": sql(database, "SELECT id,result FROM attempts WHERE result IS NOT NULL ORDER BY id"),
        }

    with serve(predecessor, database, worker=False, port=port) as api:
        dataset = api("context")["dataset"]
        accepted_lost = next_intent(api, dataset, None)
        connection = HTTPConnection("127.0.0.1", port, timeout=5)
        try:
            connection.request("POST", "/api/study/answer", json.dumps(accepted_lost),
                               {"Content-Type": "application/json"})
            # Deliberately do not consume the response. The command may have committed.
            wait_until(lambda: effects()["accepted"])
        finally:
            connection.close()
        unaccepted = next_intent(api, dataset, accepted_lost["attempt"])
        before = effects()
        assert len(before["accepted"]) == 1
        assert before["accepted"][0][0] == accepted_lost["attempt"]

    migrate(candidate, database)
    with serve(candidate, database, worker=False) as api:
        current = api("study")
        assert current["dataset"] == dataset and current["attempt"] == unaccepted["attempt"]
        replay = api("study/answer", accepted_lost)
        assert replay["rating"] == "Good", replay
        assert effects() == before
        delivered = api("study/answer", unaccepted)
        assert delivered["rating"] == "Good", delivered
        after = effects()
        assert len(after["accepted"]) == 2
        assert len(after["learning"]) == 2
        assert api("study/answer", accepted_lost) == replay
        assert api("study/answer", unaccepted) == delivered
        assert effects() == after
    print("Across replacement, replay of an accepted Answer with a lost response had zero effects and an unaccepted Answer settled exactly once.")


def qualify_providers(candidate, database, predecessor):
    seed_fixture(candidate, database, predecessor)
    sql(database, "UPDATE new_opening_settings SET opening_limit=0,tactic_limit=0")
    if predecessor is not None:
        migrate(candidate, database)
    interrupted, stopped = Event(), Event()
    entered, release, healthy = Event(), Event(), Event()

    class Feed(BaseHTTPRequestHandler):
        def do_GET(self):
            lichess = self.path == "/lichess"
            if lichess and not interrupted.is_set():
                interrupted.set()
                stopped.wait(timeout=15)
                return
            if lichess and not healthy.is_set():
                entered.set()
                if release.wait(timeout=10):
                    self.send_error(503, "fixture provider unavailable")
                return
            link = ("https://lichess.org/fixture" if lichess
                    else "https://www.chess.com/game/fixture")
            body = pgn(f'[Round "1"]\n[Link "{link}"]\n',
                       move="Kd2" if lichess else "Ke2").encode()
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_):
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Feed) as feed:
        thread = Thread(target=feed.serve_forever, daemon=True)
        thread.start()
        try:
            with serve(candidate, database, worker=False) as api:
                api("settings", {"lichess": "Learner", "chesscom": "Learner"})
                jobs = {}
                for provider in ("chesscom", "lichess"):
                    job = api("games/jobs", {"provider": provider, "operation": "all"})["id"]
                    jobs[provider] = job
                    # Freeze discovery at local feeds; decoding, intake and retry run normally.
                    cursor = {"from": 0, "through": 1000, "next": 0,
                              "windows": [f"http://127.0.0.1:{feed.server_port}/{provider}"]}
                    sql(database, "UPDATE jobs SET cursor=? WHERE id=?", (json.dumps(cursor), job))

            def status(provider, expected):
                return sql(database, "SELECT status FROM jobs WHERE id=?", (jobs[provider],)) == [
                    (expected,)]

            # Stop the normal server with the provider still holding the first
            # delivery. The restarted Games worker must recover its checkpoint.
            try:
                with serve(candidate, database):
                    assert interrupted.wait(timeout=10)
            finally:
                stopped.set()

            with serve(candidate, database) as api:
                assert entered.wait(timeout=10), "the Lichess request never reached the local feed"
                try:
                    assert api("health")["status"] == "ready"
                    dataset = api("context")["dataset"]
                    issued = wait_until(lambda: api("study/next", {"dataset": dataset}))
                    assert issued["title"] == "Due tactic", issued
                    command = {"attempt": issued["attempt"], "dataset": dataset, "played": "c2c4"}
                    accepted = api("study/answer", command)
                    assert accepted["rating"] == "Good", accepted
                    assert api("games/jobs")
                finally:
                    release.set()
                wait_until(lambda: status("chesscom", "done") and status("lichess", "failed"))
                game, = api("games")
                assert game["route"]["moves"] == ["e1e2"], game
                assert api("study/answer", command) == accepted

                healthy.set()
                assert api(f"games/jobs/{jobs['lichess']}/retry", {}) == {"id": jobs["lichess"]}
                wait_until(lambda: status("lichess", "done"))
                assert {tuple(game["route"]["moves"]) for game in api("games")} == {
                    ("e1e2",), ("e1d2",)}
                assert api("study/answer", command) == accepted
        finally:
            release.set()
            feed.shutdown()
            thread.join(timeout=5)
    assert sql(database, "SELECT count(*) FROM attempts WHERE result IS NOT NULL") == [(1,)]
    print("Both game providers delivered through Games, and a held then failed provider left Study acceptance and replay independent.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("predecessor", type=Path, nargs="?",
                        help="schema-44 binary for migration and previous-release Answer recovery")
    args = parser.parse_args()
    candidate = args.candidate.resolve()
    predecessor = args.predecessor.resolve() if args.predecessor is not None else None
    with TemporaryDirectory(prefix="tl-order-", dir="/tmp") as root:
        fixture = Path(root).resolve()
        qualify_preparation_shutdown(candidate, fixture / "shutdown.sqlite3")
        qualify_rollover(candidate, fixture / "tempo.sqlite3", predecessor)
        qualify_providers(candidate, fixture / "providers.sqlite3", predecessor)
        if predecessor is not None:
            qualify_predecessor_answers(candidate, predecessor, fixture / "answers.sqlite3")
