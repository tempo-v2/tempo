"""Stop accidental expansion of the optional explanation's dependencies.

These source checks complement the SQL, router and mounted consumer tests.
"""
from pathlib import Path
import re


def require(actual, allowed, site):
    if actual != allowed:
        raise SystemExit(f"{site} changed its dependencies, review {actual ^ allowed}")


# These two tiny modules have closed import lists. Match the complete
# statements, then reject every remaining import and re-export form.
for name, imports in {
    "tactic_lesson.js": [
        'import { Chess } from "chess.js";',
        'import { arrowBrush } from "./arrow_presentation.js";',
    ],
    "tactic_explanation.jsx": [
        'import React, { useEffect, useState } from "react";',
        'import { readViewWithRetry, visibleRead } from "./api.js";',
        'import { decodeLesson, presentLessonFrame } from "./tactic_lesson.js";',
    ],
}.items():
    source = Path("ui/src", name).read_text()
    for statement in imports:
        if source.count(statement) != 1:
            raise SystemExit(f"{name} changed its dependencies, review {statement}")
        source = source.replace(statement, "")
    if re.search(r'\b(import|require|fetch|XMLHttpRequest|localStorage|sessionStorage|document|window|globalThis)\b|\bexport\s+(?!function\s)', source):
        raise SystemExit(f"{name} changed its dependencies or acquired an ambient capability")


for file in ["src/tactic_lesson.rs", "src/chess/evidence.rs", "src/chess/limit.rs",
             "src/chess/forks.rs", "src/chess/mates.rs", "src/chess/exchanges.rs",
             "src/chess/line_tactics.rs"]:
    source = Path(file).read_text().split("#[cfg(test)]")[0]
    allowed = "super|anyhow|std|pgn_reader|serde"
    if file == "src/tactic_lesson.rs":
        allowed = "serde"
        source = source.replace("use crate::chess::evidence::{Contrast, Evidence, Frame, Pattern};", "")
    # Check every use, including bare, aliased and absolute crate imports.
    # Only an approved path with an explicit module separator may pass.
    if re.search(rf'\buse\b(?!\s+(?:{allowed})\s*::)', source):
        raise SystemExit(f"{file} acquired an unapproved import")
    # Strip the exact permitted standard library paths first. This covers
    # nested imports (including groups and aliases) and fully qualified uses.
    source = source.replace("std::time::Instant", "").replace("std::iter::once", "")
    source = source.replace("std::result::Result", "").replace("std::cmp::Reverse", "")
    if file == "src/chess/limit.rs":
        source = source.replace("""use std::{
    cell::Cell,
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};""", "")
    if re.search(r'\bstd\b|\buse\s*\{|\bextern\s+crate', source):
        raise SystemExit(f"{file} acquired a standard library or grouped capability")
    if re.search(r'\b(crate|rusqlite|tokio|reqwest|axum|fs|process|net|thread)\s*::|super\s*::\s*super', source):
        raise SystemExit(f"{file} must remain a pure value consumer")


def consumers(folder, suffixes, pattern):
    return {str(p) for p in Path(folder).rglob("*") if p.suffix in suffixes
            and re.search(pattern, p.read_text())}


require(consumers("src", {".rs"}, r'\b(tactic_lesson|tactic_explanation|chess::evidence|ReadTacticExplanation)\b'),
        {"src/main.rs", "src/application.rs", "src/db/interactive.rs", "src/tactic_lesson.rs",
         "src/db/interactive/tactic_explanation.rs"}, "native explanation users")
require(consumers("ui/src", {".js", ".jsx"}, r'tactic_lesson\.js|tactic_explanation\.jsx|tactics/explanations/'),
        {"ui/src/tactic_explanation.jsx", "ui/src/puzzle_play.jsx", "ui/src/study.jsx"}, "board consumers")
