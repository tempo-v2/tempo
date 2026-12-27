"""The stopped import can use a verified archive without accessing the live service."""
import gzip
import hashlib
import json
from pathlib import Path
import sqlite3
import tempfile
import unittest

import stage_trend_history as history


class StagedArchive(unittest.TestCase):
    def test_reuse_requires_both_digests_dataset_and_accepted_prefixes(self):
        with tempfile.TemporaryDirectory() as work:
            base = Path(work)
            db = base / "prior.sqlite3"
            conn = sqlite3.connect(db)
            conn.executescript("""
                PRAGMA user_version=113;
                CREATE TABLE metadata(dataset);
                INSERT INTO metadata VALUES ('dataset');
                CREATE TABLE simple_game_tactic_work(id INTEGER PRIMARY KEY,revision,
                    collection_detector_revision,cutoff_excluded,game_id,candidates,
                    engine,scores,exchange_variations,legal,cursor,review_saved,outcome,
                    ply,position_id,fen,played);
            """)
            legal = ["a2a3", "a2a4"]
            finding = dict(ply=0, position="position", fen="start", played="a2a3", legal=legal)
            roots = [dict(first_move=move, score=dict(kind="centipawns", white=1)) for move in legal]

            def add(game, count, cursor, *, revision=2, collection=None, retired=0,
                    reviewed=0, outcome=None, scores=roots, candidate=finding):
                conn.execute("INSERT INTO simple_game_tactic_work VALUES "
                             "(NULL,?,?,?,?,?,'SF',?,NULL,?,?,?,?,0,'position','start','a2a3')",
                             (revision, collection, retired, game, json.dumps(candidate),
                              json.dumps(scores[:count]), json.dumps(legal), cursor, reviewed, outcome))

            add("keep", 2, 3, reviewed=1, outcome="published")
            add("partial", 1, 1)
            add("retired", 2, 2, retired=1)
            add("old", 2, 2, revision=1)
            add("collection", 2, 2, collection=2)
            add("empty", 0, 1)
            add("cursor ahead", 1, 2)
            add("unaccepted", 2, 1)
            add("wrong prefix", 1, 1, scores=roots[::-1])
            add("wrong address", 1, 1, candidate={**finding, "ply": 2})
            add("already reviewed", 1, 1, reviewed=1)
            add("settled", 1, 1, outcome="kept")
            conn.commit()
            conn.close()
            archive = base / "tactic-predecessor.sqlite3.gz"
            archive.write_bytes(gzip.compress(db.read_bytes()))
            manifest = base / "tactic-predecessor.json"
            receipt = dict(archive=archive.name, source=dict(schema=113, dataset="dataset"),
                           bytes=archive.stat().st_size, sqlite_bytes=db.stat().st_size,
                           sha256=hashlib.sha256(archive.read_bytes()).hexdigest(),
                           sqlite_sha256=hashlib.sha256(db.read_bytes()).hexdigest())
            target = base / "prior.sqlite3.trend-history"
            for bad in ("sha256", "sqlite_sha256", "source"):
                invalid = dict(schema=113, dataset="changed") if bad == "source" else "bad"
                manifest.write_text(json.dumps({**receipt, bad: invalid}))
                with self.assertRaises(ValueError):
                    history.stage(manifest, db)
                self.assertFalse(target.exists())
            manifest.write_text(json.dumps(receipt))
            report = history.stage(manifest, db)
            self.assertEqual((report["frames"], report["partial_frames"]), (2, 1))
            frame, partial, metadata = target.read_bytes().splitlines()
            self.assertEqual(json.loads(frame)[0], "keep")
            self.assertEqual(json.loads(partial), ["partial", finding, "SF", json.dumps(roots[:1]), None])
            digest = hashlib.sha256(frame + b"\n" + partial + b"\n").hexdigest()
            self.assertEqual(json.loads(metadata), ["dataset", 2, digest])
            with self.assertRaises(ValueError):
                history.stage(manifest, db)
            self.assertEqual(hashlib.sha256(db.read_bytes()).hexdigest(), receipt["sqlite_sha256"])
