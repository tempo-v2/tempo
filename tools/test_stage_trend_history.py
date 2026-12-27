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
    def test_reuse_requires_both_digests_dataset_and_complete_frames(self):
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
                    engine,scores,exchange_variations,legal);
                INSERT INTO simple_game_tactic_work VALUES
                  (1,2,NULL,0,'keep','{}','SF','[1]',NULL,'["e2e4"]'),
                  (2,2,NULL,1,'retired','{}','SF','[1]',NULL,'["e2e4"]'),
                  (3,1,NULL,0,'old','{}','SF','[1]',NULL,'["e2e4"]'),
                  (4,2,NULL,0,'partial','{}','SF','[]',NULL,'["e2e4"]'),
                  (5,2,2,0,'collection','{}','SF','[1]',NULL,'["e2e4"]');
            """)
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
            self.assertEqual(history.stage(manifest, db)["frames"], 1)
            frame, metadata = target.read_bytes().splitlines()
            self.assertEqual(json.loads(frame)[0], "keep")
            self.assertEqual(json.loads(metadata),
                             ["dataset", 1, hashlib.sha256(frame + b"\n").hexdigest()])
            with self.assertRaises(ValueError):
                history.stage(manifest, db)
            self.assertEqual(hashlib.sha256(db.read_bytes()).hexdigest(), receipt["sqlite_sha256"])
