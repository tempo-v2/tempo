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
            ('ui/src/tactic_explanation.jsx', 'const post = () => fetch("/api/study/answer");'),
            ('src/chess/evidence.rs', 'use std::{fs};'),
            ('src/chess/evidence.rs', 'use rusqlite as sql; fn accidental() { let _ = sql::Connection::open_in_memory(); }'),
            ('src/chess/evidence.rs', 'use ::rusqlite as sql;'),
            ('src/chess/evidence.rs', 'use rusqlite;'),
            ('src/chess/evidence.rs', 'use rusqlite :: Connection;'),
            ('src/chess/evidence.rs', 'fn accidental() { let _ = rusqlite :: Connection::open_in_memory(); }'),
            ('src/tactic_lesson.rs', 'use crate as app;'),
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
