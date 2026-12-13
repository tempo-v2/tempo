import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import benchmark_game_tactic_depth as benchmark


FEN = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1"


class BenchmarkBoundaryTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.path = Path(self.temp.name).resolve()
        self.checkpoint = self.path / "searches.sqlite3"
        self.cohort = self.path / "cohort.json"
        self.cohort.write_text(json.dumps({
            "format": 2,
            "cards": [{
                "card": "fixture",
                "mate": False,
                "positions": [{"fen": FEN, "root": True, "legal": ["e2e4"]}],
            }],
        }))

    def command(self, checkpoint, *args):
        return [
            sys.executable, benchmark.__file__, self.cohort,
            sys.executable, sys.executable, checkpoint, *args,
        ]

    def test_actual_cli_rejects_unrelated_database_without_mutation(self):
        with sqlite3.connect(self.checkpoint) as db:
            db.execute("CREATE TABLE sentinel(value TEXT)")
            db.execute("INSERT INTO sentinel VALUES ('untouched')")
        db.close()
        fingerprint = hashlib.sha256(self.checkpoint.read_bytes()).hexdigest()

        for args in ((), ("--summary-only",)):
            result = subprocess.run(self.command(self.checkpoint, *args), capture_output=True, timeout=5)
            self.assertEqual(result.returncode, 2, result.stderr)
            self.assertIn(b"does not contain a benchmark checkpoint", result.stderr)
            self.assertEqual(hashlib.sha256(self.checkpoint.read_bytes()).hexdigest(), fingerprint)
            self.assertEqual(set(self.path.iterdir()), {self.cohort, self.checkpoint})

    def test_hardlink_and_symlink_never_become_checkpoint(self):
        self.checkpoint.write_bytes(b"read-only data")
        hardlink = self.path / "hardlink.sqlite3"
        symlink = self.path / "symlink.sqlite3"
        hardlink.hardlink_to(self.checkpoint)
        symlink.symlink_to(self.checkpoint)
        for path in (self.checkpoint, hardlink, symlink):
            with self.assertRaisesRegex(ValueError, "without aliases"):
                benchmark.open_checkpoint(path, "fixture", False)
        self.assertEqual(self.checkpoint.read_bytes(), b"read-only data")

    def test_resume_preserves_receipt_and_rejects_mismatch_or_second_writer(self):
        db, lock = benchmark.open_checkpoint(self.checkpoint, "fixture", False)
        try:
            with db:
                db.execute("INSERT INTO searches VALUES (?,14,'e2e4',1,1,'{}')", (FEN,))
            with self.assertRaisesRegex(ValueError, "already owns"):
                benchmark.open_checkpoint(self.checkpoint, "fixture", False)
            summary, summary_lock = benchmark.open_checkpoint(self.checkpoint, "fixture", True)
            try:
                self.assertIsNone(summary_lock)
                self.assertEqual(summary.execute("SELECT count(*) FROM searches").fetchone(), (1,))
            finally:
                summary.close()
            self.assertEqual(
                db.execute("PRAGMA max_page_count").fetchone()[0]
                * db.execute("PRAGMA page_size").fetchone()[0],
                benchmark.MAX_CHECKPOINT_BYTES,
            )
        finally:
            db.close()
            os.close(lock)
        with self.assertRaisesRegex(ValueError, "another cohort"):
            benchmark.open_checkpoint(self.checkpoint, "different engine", False)
        db, lock = benchmark.open_checkpoint(self.checkpoint, "fixture", False)
        try:
            self.assertEqual(db.execute("SELECT count(*) FROM searches").fetchone(), (1,))
        finally:
            db.close()
            os.close(lock)

    def test_empty_material_is_rejected_and_unverified_mate_is_reported(self):
        cohort = {"format": 2, "cards": [{"card": "fixture", "mate": False, "positions": []}]}
        self.cohort.write_text(json.dumps(cohort))
        with self.assertRaisesRegex(ValueError, "no solver positions"):
            benchmark.load_cohort(self.cohort)
        db, lock = benchmark.open_checkpoint(self.checkpoint, "fixture", False)
        try:
            cohort["cards"][0].update(mate=True, mate_verified=True, mate_proof=None)
            counts = benchmark.summarize(db, cohort)
            self.assertEqual(counts["exact_mate_cards"], 0)
            self.assertEqual(counts["unverified_mate_cards"], 1)
        finally:
            db.close()
            os.close(lock)

    def test_native_wrapper_stops_on_timeout_and_reply_budget(self):
        wrapper = self.path / "wrapper"
        pid_file = self.path / "pid"
        for action, expected_error in (
            ("time.sleep(10)", TimeoutError),
            ("sys.stdout.write('x' * 65536); sys.stdout.flush(); time.sleep(10)", ValueError),
        ):
            wrapper.write_text(
                f"#!{sys.executable}\nimport os, sys, time\n"
                f"open({str(pid_file)!r}, 'w').write(str(os.getpid()))\n{action}\n"
            )
            wrapper.chmod(0o700)
            with patch.object(benchmark, "WRAPPER_SECONDS", 0.4):
                with patch.object(benchmark, "MAX_REPLY_BYTES", 8192):
                    with self.assertRaises(expected_error):
                        benchmark.native_analysis(wrapper, sys.executable, FEN, 14, "e2e4", ["e2e4"])
            with self.assertRaises(ProcessLookupError):
                os.kill(int(pid_file.read_text()), 0)


if __name__ == "__main__":
    unittest.main()
