"""Qualify packaged Study preparation and independent optional sources."""
import argparse
from contextlib import closing, contextmanager
from datetime import date, timedelta
import fcntl
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Event, Thread
from urllib.request import urlopen

from qualify_game_ir import assert_clean_exit, pgn, serve, sql, stopped_cleanly, unused_port, wait_until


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
            assert running, ("forecast worker exited before the requested stop", worker.returncode, errors)
            assert_clean_exit(worker.returncode, errors.decode(errors="replace"))


@contextmanager
def packaged_service(candidate, database, worker, env=None):
    port = unused_port()
    flags = [] if worker else ["--no-worker"]
    with subprocess.Popen([candidate, "serve", database, str(port), *flags],
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env) as service:
        try:
            def healthy():
                if service.poll() is not None:
                    _, errors = service.communicate()
                    raise AssertionError(("premature server exit", service.returncode, errors))
                with urlopen(f"http://127.0.0.1:{port}/api/health", timeout=1) as response:
                    return json.load(response)["status"] == "ready"

            wait_until(healthy, timeout=5)
            yield service, port
        finally:
            if service.poll() is None:
                service.kill()
                service.wait(timeout=5)


def assert_writer_released(database):
    with database.with_suffix(".worker.lock").open("rb") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)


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

        with packaged_service(candidate, database, worker=False) as (service, _):
            wait_until(writer_claimed, timeout=5)
            service.terminate()
            try:
                service.wait(timeout=0.25)
            except subprocess.TimeoutExpired:
                pass
            else:
                _, errors = service.communicate()
                raise AssertionError(("service exited with the claimed Study seed still blocked",
                                      service.returncode, errors))
            reader.rollback()
            output, errors = service.communicate(timeout=8)
            assert_clean_exit(service.returncode, errors, output)
        assert reader.execute("SELECT ready FROM prepared_queue_state").fetchone() == (1,)
        assert_writer_released(database)

        reader.execute("UPDATE prepared_queue_state SET ready=0,cursor=''")
        reader.commit()
        reader.execute("BEGIN")
        reader.execute("SELECT ready FROM prepared_queue_state").fetchone()
        with packaged_service(candidate, database, worker=False) as (service, _):
            wait_until(writer_claimed, timeout=5)
            service.terminate()
            # Leave the reader in place past SQLite's commit wait. A claimed
            # transaction must report the failed commit and roll back.
            output, errors = service.communicate(timeout=8)
            assert service.returncode == 1 and "Study seed failed while stopping" in errors, (
                service.returncode, errors)
            assert not stopped_cleanly(output), (service.returncode, errors, output)
        reader.rollback()
        assert reader.execute("SELECT ready,cursor FROM prepared_queue_state").fetchone() == (0, "")
        assert_writer_released(database)

        reader.execute("UPDATE prepared_queue_state SET ready=0,cursor=''")
        reader.commit()
        probe.execute("BEGIN IMMEDIATE")
        try:
            with packaged_service(candidate, database, worker=False) as (service, _):
                service.terminate()
                output, errors = service.communicate(timeout=8)
                assert_clean_exit(service.returncode, errors, output)
            assert reader.execute("SELECT ready,cursor FROM prepared_queue_state").fetchone() == (0, "")
            assert_writer_released(database)
        finally:
            probe.rollback()

    for _ in range(3):
        with serve(candidate, database, worker=False, require_ack=True):
            wait_until(lambda: sql(database, "SELECT ready FROM prepared_queue_state") == [(1,)])
        assert_writer_released(database)
    assert sql(database, "PRAGMA integrity_check") == [("ok",)]
    assert sql(database, "PRAGMA foreign_key_check") == []
    print("SIGTERM drained a claimed Study seed, reported a failed commit, left an unclaimed seed unchanged, and allowed three clean restarts.")


def qualify_partial_body_shutdown(candidate, database):
    with packaged_service(candidate, database, worker=False) as (service, port):
        with socket.create_connection(("127.0.0.1", port), timeout=1) as held:
            held.sendall(
                f"POST /api/settings HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n"
                "Content-Type: application/json\r\nContent-Length: 100\r\n\r\n{".encode()
            )
            try:
                unexpected = held.recv(1)
            except TimeoutError:
                pass
            else:
                raise AssertionError(("partial request ended before SIGTERM", unexpected))
            service.terminate()
            output, errors = service.communicate(timeout=8)
            assert_clean_exit(service.returncode, errors, output)
    assert_writer_released(database)
    print("An incomplete JSON request could not stall server shutdown.")


def qualify_staging_shutdown(candidate, database):
    seed_fixture(candidate, database)
    staging = database.with_suffix(".uploads").resolve()
    staging.mkdir(mode=0o700)
    orphan = staging / ("a" * 32)
    retained = staging / ("b" * 32)
    orphan.write_bytes(b"unreferenced")
    retained.write_bytes(b"referenced")
    sql(database, """INSERT INTO jobs(provider,username,operation,status,upload_file)
                    VALUES('pgn','Learner','upload','failed',?)""", (retained.name,))

    hook = database.with_suffix(".dylib" if sys.platform == "darwin" else ".so")
    source = Path(__file__).with_name("qualify_hold_staging_unlink.c")
    flags = ["-dynamiclib"] if sys.platform == "darwin" else ["-shared", "-fPIC"]
    links = [] if sys.platform == "darwin" else ["-ldl"]
    subprocess.run(["cc", *flags, "-o", hook, source, *links], timeout=20, check=True,
                   capture_output=True)
    entered = database.with_suffix(".unlink-entered")
    release = database.with_suffix(".unlink-release")
    env = {
        **os.environ,
        ("DYLD_INSERT_LIBRARIES" if sys.platform == "darwin" else "LD_PRELOAD"): str(hook),
        "TEMPO_TEST_HELD_UPLOAD": str(orphan),
        "TEMPO_TEST_UNLINK_ENTERED": str(entered),
        "TEMPO_TEST_UNLINK_RELEASE": str(release),
    }
    with packaged_service(candidate, database, worker=False, env=env) as (service, _):
        try:
            wait_until(entered.is_file, timeout=5)
            service.terminate()
            try:
                service.wait(timeout=.25)
            except subprocess.TimeoutExpired:
                pass
            else:
                _, errors = service.communicate()
                raise AssertionError(("server exited while staged-file cleanup was active",
                                      service.returncode, errors))
            try:
                assert_writer_released(database)
            except BlockingIOError:
                pass
            else:
                raise AssertionError("writer ownership was released before cleanup finished")
        finally:
            release.touch()
        output, errors = service.communicate(timeout=8)
        assert_clean_exit(service.returncode, errors, output)
    assert_writer_released(database)
    assert not orphan.exists() and retained.read_bytes() == b"referenced"

    orphan.write_bytes(b"another orphan")
    with serve(candidate, database, worker=False, require_ack=True):
        wait_until(lambda: not orphan.exists(), timeout=5)
    assert retained.read_bytes() == b"referenced"
    assert_writer_released(database)
    print("SIGTERM joined a held staged-file unlink before releasing database ownership. Restart kept the referenced upload.")


def qualify_rollover(candidate, database, predecessor):
    yesterday = seed_fixture(candidate, database, predecessor)
    stop_forecast_worker(candidate, database)
    if predecessor is not None:
        migrate(candidate, database)
    with serve(candidate, database, worker=False, require_ack=True) as api:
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
    with serve(candidate, database, worker=False, require_ack=True) as api:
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
    interrupted, disconnected = Event(), Event()
    entered, release, healthy = Event(), Event(), Event()

    class Feed(BaseHTTPRequestHandler):
        def do_GET(self):
            lichess = self.path == "/lichess"
            if lichess and not interrupted.is_set():
                interrupted.set()
                self.connection.settimeout(5)
                try:
                    if self.connection.recv(1) == b"":
                        disconnected.set()
                except ConnectionResetError:
                    disconnected.set()
                except TimeoutError:
                    pass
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
            with serve(candidate, database, worker=False, require_ack=True) as api:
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

            # Keep HTTP alive with a partial upload. A detached provider would
            # close its socket only when the OS exits the whole process.
            with packaged_service(candidate, database, worker=True) as (service, port):
                assert interrupted.wait(timeout=10)
                with socket.create_connection(("127.0.0.1", port), timeout=2) as held:
                    held.sendall(
                        f"POST /api/games/uploads HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n"
                        "Content-Type: application/json\r\nContent-Length: 100\r\n\r\n{".encode()
                    )

                    def upload_held():
                        with closing(HTTPConnection("127.0.0.1", port, timeout=1)) as other:
                            other.request("POST", "/api/games/uploads", body=b"{}",
                                          headers={"Content-Type": "application/json"})
                            with other.getresponse() as response:
                                return (response.status == 503
                                        and json.load(response)["code"] == "pgn_receive_busy")

                    wait_until(upload_held, timeout=2)
                    service.terminate()
                    assert disconnected.wait(timeout=3), "held provider was not cancelled during HTTP drain"
                    assert service.poll() is None, "process exited instead of draining HTTP"
                output, errors = service.communicate(timeout=8)
                assert_clean_exit(service.returncode, errors, output)

            assert_writer_released(database)
            assert sql(database, """SELECT status,json_extract(cursor,'$.next'), upload_file
                                   FROM jobs WHERE id=?""", (jobs["lichess"],)) == [("running", 0, None)]

            with serve(candidate, database, require_ack=True) as api:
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
        qualify_partial_body_shutdown(candidate, fixture / "partial.sqlite3")
        qualify_staging_shutdown(candidate, fixture / "staging.sqlite3")
        qualify_rollover(candidate, fixture / "tempo.sqlite3", predecessor)
        qualify_providers(candidate, fixture / "providers.sqlite3", predecessor)
        if predecessor is not None:
            qualify_predecessor_answers(candidate, predecessor, fixture / "answers.sqlite3")
