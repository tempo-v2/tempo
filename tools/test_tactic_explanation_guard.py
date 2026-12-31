"""Exercise the actual dependency checker against controlled source changes."""
import runpy
import unittest
from pathlib import Path
from unittest.mock import patch


class ExplanationGuard(unittest.TestCase):
    def test_rejects_indirect_and_ambient_dependencies(self):
        original = Path.read_text
        guard = 'tools/check_tactic_explanation.py'
        for file, addition in [
            ('ui/src/tactic_lesson.js', 'import "./api.js";'),
            ('ui/src/tactic_lesson.js', 'import {\n api,\n} from "./api.js";'),
            ('ui/src/tactic_lesson.js', 'export * from "./api.js";'),
            ('ui/src/tactic_explanation.jsx', 'import { commandAttempt } from "./api.js";'),
            ('ui/src/tactic_explanation.jsx', 'const post = () => fetch("/api/study/answer");'),
            ('ui/src/tactic_lesson.js', 'const online = navigator.onLine;'),
            ('ui/src/tactic_explanation.jsx', 'const offline = !navigator.onLine;'),
            ('src/chess/evidence.rs', 'use super::{super::study::AnswerAction};'),
            ('src/chess.rs', 'use super::study;'),
            ('src/chess.rs', 'fn accidental() { let _ = io::stdin().read(&mut [0]); }'),
            ('src/chess/evidence.rs', 'use super::io::{stdin, Read};'),
            ('src/chess/evidence.rs', 'use super::{io, Read};'),
            ('src/chess.rs', 'mod history;'),
            ('src/chess/evidence.rs', 'mod extra { }'),
            ('src/chess/evidence.rs', 'fn accidental() { eprintln!("hello"); }'),
            ('src/chess/evidence.rs', 'fn accidental() { dbg!(1); }'),
            ('src/review.rs', 'use crate::chess::{evidence::verify, limit::ProofBudget};'),
            ('src/review.rs', 'use crate :: chess :: {evidence, limit};'),
            ('src/chess.rs', 'fn accidental() { let _ = std::env::var("HOME"); }'),
            ('src/chess/evidence.rs', 'use std::{fs};'),
            ('src/chess/evidence.rs', 'use rusqlite as sql; fn accidental() { let _ = sql::Connection::open_in_memory(); }'),
            ('src/chess/evidence.rs', 'use ::rusqlite as sql;'),
            ('src/chess/evidence.rs', 'use rusqlite;'),
            ('src/chess/evidence.rs', 'use rusqlite :: Connection;'),
            ('src/chess/evidence.rs', 'fn accidental() { let _ = rusqlite :: Connection::open_in_memory(); }'),
            ('src/tactic_lesson.rs', 'use crate as app;'),
            ('src/chess/limit.rs', 'fn accidental() { unrelated::read(); }'),
            ('src/chess/evidence.rs', 'fn accidental() { let _ = ::tempfile::NamedTempFile::new(); }'),
            ('src/chess/evidence.rs', 'fn accidental() { let _ = ::rand::random::<u32>(); }'),
            ('src/chess/evidence.rs', 'use std::{net::TcpStream as Stream};'),
            ('src/tactic_lesson.rs', 'use crate::study;'),
        ]:
            def modified(path, *args, **kwargs):
                content = original(path, *args, **kwargs)
                return addition + '\n' + content if str(path) == file else content

            with self.subTest(addition=addition), patch.object(Path, "read_text", modified):
                with self.assertRaisesRegex(SystemExit, Path(file).name):
                    runpy.run_path(guard)
        runpy.run_path(guard)

    def test_checks_production_helpers_after_test_modules(self):
        original = Path.read_text
        guard = 'tools/check_tactic_explanation.py'
        for file in ['src/chess/evidence.rs', 'src/chess/mates.rs']:
            def modified(path, *args, **kwargs):
                content = original(path, *args, **kwargs)
                if str(path) == file:
                    content += """
fn unexpected() -> anyhow::Result<()> {
    let _ = rusqlite::Connection::open_in_memory()?;
    Ok(())
}
"""
                return content

            with self.subTest(file=file), patch.object(Path, "read_text", modified):
                with self.assertRaisesRegex(SystemExit, Path(file).name):
                    runpy.run_path(guard)
        runpy.run_path(guard)
