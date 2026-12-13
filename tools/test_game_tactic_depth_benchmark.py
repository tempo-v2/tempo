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

    def test_cli_executes_pinned_analyzer_and_engine_after_sources_are_replaced(self):
        analyzer = self.path / "analyzer"
        engine = self.path / "engine"
        replacement_analyzer = self.path / "replacement-analyzer"
        replacement_engine = self.path / "replacement-engine"
        template = (
            f"#!{sys.executable}\n"
            "import json, os, subprocess, sys\n"
            "{replace_sources}"
            "request = json.load(sys.stdin)\n"
            "engine = subprocess.check_output([sys.argv[1]]).decode()\n"
            "print(json.dumps(dict(status='evaluated', depth=request['options']['depth'],"
            " engine='Stockfish ' + {name!r} + ':' + engine, lines=[dict(first_move='e2e4',"
            " variation=['e2e4'], score=dict(kind='centipawns', white=15))])))\n"
        )
        replacement_analyzer.write_text(template.format(replace_sources="", name="replacement"))
        replacement_engine.write_text("#!/bin/sh\nprintf '%s' replacement\n")
        engine.write_text("#!/bin/sh\nprintf '%s' original\n")
        replacements = [(str(replacement_analyzer), str(analyzer)), (str(replacement_engine), str(engine))]
        analyzer.write_text(template.format(
            replace_sources=f"for source, target in {replacements!r}:\n"
                            "    if os.path.exists(source):\n"
                            "        os.replace(source, target)\n",
            name="original",
        ))
        for executable in (analyzer, engine, replacement_analyzer, replacement_engine):
            executable.chmod(0o700)
        command = [sys.executable, benchmark.__file__, self.cohort, analyzer, engine, self.checkpoint]
        result = subprocess.run(command, capture_output=True, timeout=5)
        self.assertEqual(result.returncode, 0, result.stderr)
        with sqlite3.connect(self.checkpoint) as db:
            rows = db.execute(
                "SELECT depth, complete, json_extract(result, '$.analysis.engine') "
                "FROM searches ORDER BY depth"
            ).fetchall()
            self.assertEqual(rows, [(depth, 1, "Stockfish original:original") for depth in (14, 16, 18)])
        db.close()
        restarted = subprocess.run(command, capture_output=True, timeout=5)
        self.assertEqual(restarted.returncode, 2, restarted.stderr)
        self.assertIn(b"Checkpoint belongs to another", restarted.stderr)

    def test_cli_rejects_malformed_success_frames_without_checkpoint_receipts(self):
        base = {"first_move": "e2e4", "variation": ["e2e4"], "score": {"kind": "centipawns", "white": 15}}
        cases = {
            "root-only": ({"first_move": "e2e4"}, "Stockfish fixture"),
            "wrong-engine": (base, "Other engine"),
            "bad-score": (dict(base, score={"kind": "centipawns", "white": 2 ** 31}), "Stockfish fixture"),
            "bad-mate": (dict(base, score={"kind": "mate", "winner": "white", "moves": 0}), "Stockfish fixture"),
            "bad-pv": (dict(base, variation=["d2d4"]), "Stockfish fixture"),
            "noncanonical-pv": (dict(base, variation=["e2e4", "a7a8Q"]), "Stockfish fixture"),
        }
        for name, (line, engine) in cases.items():
            with self.subTest(name=name):
                analyzer = self.path / (name + "-analyzer")
                checkpoint = self.path / (name + ".sqlite3")
                analyzer.write_text(
                    f"#!{sys.executable}\nimport json, sys\n"
                    "request = json.load(sys.stdin)\n"
                    f"print(json.dumps(dict(status='evaluated', engine={engine!r},"
                    f" depth=request['options']['depth'], lines={[line]!r})))\n"
                )
                analyzer.chmod(0o700)
                result = subprocess.run(
                    [sys.executable, benchmark.__file__, self.cohort, analyzer, sys.executable, checkpoint],
                    capture_output=True, timeout=5,
                )
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn(b"Native analysis returned", result.stderr)
                with sqlite3.connect(checkpoint) as db:
                    self.assertEqual(db.execute("SELECT count(*) FROM searches").fetchone(), (0,))
                db.close()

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
