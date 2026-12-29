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
        'import { readViewWithRetry, visibleOpeningReport, visibleRead } from "./api.js";',
        'import { decodeLesson, presentLessonFrame } from "./tactic_lesson.js";',
    ],
}.items():
    source = Path("ui/src", name).read_text()
    for statement in imports:
        if source.count(statement) != 1:
            raise SystemExit(f"{name} changed its dependencies, review {statement}")
        source = source.replace(statement, "")
    if re.search(r'\b(import|require|fetch|XMLHttpRequest|localStorage|sessionStorage|document|window|globalThis|navigator|location|indexedDB|self|WebSocket|EventSource|Worker|BroadcastChannel|caches|process|eval|Function)\b|\bexport\s+(?!function\s)', source):
        raise SystemExit(f"{name} changed its dependencies or acquired an ambient capability")


for file in ["src/chess.rs", "src/tactic_lesson.rs", "src/chess/evidence.rs", "src/chess/limit.rs",
             "src/chess/forks.rs", "src/chess/mates.rs", "src/chess/exchanges.rs",
             "src/chess/line_tactics.rs"]:
    # Production helpers can follow inline tests. Account for the exact
    # test-only prelude without dropping any of the remaining source.
    source = Path(file).read_text()
    # The proof closure has six children. An additional source file needs
    # an explicit review and the same capability checks as its siblings.
    expected = ["evidence", "limit", "exchanges", "forks", "line_tactics", "mates"] if file == "src/chess.rs" else []
    declarations = source.replace("#[cfg(test)]\nmod tests", "", 1)
    if re.findall(r"\bmod\s+(\w+)", declarations) != expected or re.search(r"#\s*\[\s*path\b", source):
        raise SystemExit(f"{file} changed the reviewed module set")
    macros = set(re.findall(r"\b(\w+)\s*!(?=\s*[(\[{])", source))
    # The Rust expression if !(...) also matches this pattern.
    if macros - {"if", "anyhow", "assert", "assert_eq", "bail", "ensure", "format", "matches", "panic", "vec"}:
        raise SystemExit(f"{file} acquired an unapproved macro")
    if file in {"src/chess/exchanges.rs", "src/chess/mates.rs",
                "src/chess/line_tactics.rs", "src/chess/forks.rs"}:
        helpers = "{parse_move, position}" if file in {"src/chess/exchanges.rs", "src/chess/forks.rs"} else "position"
        source = source.replace(f"""#[cfg(test)]
mod tests {{
    use super::*;
    use crate::chess::{helpers};
    use std::time::Duration;""", "", 1)
    allowed = "super|anyhow|std|pgn_reader|serde"
    if file == "src/chess.rs":
        # The parent defines clean_capture_before as well as existing PGN
        # parsers. Keep their exact stream, formatting and timing imports.
        allowed = "anyhow|pgn_reader|serde"
        source = source.replace("#[cfg(test)]\nmod tests {\n    use super::*;", "", 1)
        source = source.replace("use canonical UCI", "")
        source = source.replace("use line_tactics::{Kind, Root};", "")
        source = source.replace("""use std::{
    collections::BTreeMap,
    io::{self, Read},
    ops::ControlFlow,
    time::Instant,
};""", "")
        for path in ("str::from_utf8", "convert::Infallible", "mem::replace", "io::Read",
                     "io::SeekFrom::Start", "io::Seek", "fmt::Display", "fmt::Formatter",
                     "fmt::Result", "error::Error", "sync::atomic::AtomicBool",
                     "sync::atomic::Ordering::Relaxed"):
            source = re.sub(r"\bstd::" + re.escape(path) + r"\b", "", source)
        # The local io alias is used only for parser result and timeout types.
        source = re.sub(r"\bio::(?:Result|ErrorKind::TimedOut)\b", "", source)
    if file == "src/tactic_lesson.rs":
        allowed = "serde"
        source = source.replace("use crate::chess::evidence::{Contrast, Evidence, Frame, Pattern};", "")
    # Check every use, including bare, aliased and absolute crate imports.
    # Only an approved path with an explicit module separator may pass.
    if re.search(rf'\buse\b(?!\s+(?:{allowed})\s*::)', source):
        raise SystemExit(f"{file} acquired an unapproved import")
    # Strip one leading parent qualifier. A second parent inside a
    # grouped use would cross the Chess boundary into the application.
    parents = source.replace("use super::", "").replace("pub(super)", "")
    for name in ("clean_capture_before", "clean_piece_capture", "parse_move", "Route", "MAX_PLIES"):
        parents = parents.replace("super::" + name, "")
    if re.search(r'\bsuper\b|\b(?:include(?:_bytes|_str)?|env|option_env)!', parents):
        raise SystemExit(f"{file} escaped the proof module")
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
    if re.search(r'\b(?:std|io)\b|\buse\s*\{|\bextern\s+crate', source):
        raise SystemExit(f"{file} acquired a standard library or grouped capability")
    if re.search(r'\b(crate|rusqlite|tokio|reqwest|axum|fs|process|net|thread)\s*::|super\s*::\s*super', source):
        raise SystemExit(f"{file} must remain a pure value consumer")
    # Unimported module paths can also acquire capabilities. Include the
    # sibling chess modules and primitive types used by these algorithms.
    paths = set(re.findall(r'(?<![.\w:])(?:::\s*)?([a-z_]\w*)\s*::', source))
    permitted = set(allowed.split("|")) - {"std"}
    if file == "src/chess.rs":
        permitted.update({"blake3", "fen", "uci", "forks", "limit", "line_tactics", "self"})
    if file.startswith("src/chess/"):
        permitted.update({"attacks", "exchanges", "forks", "limit", "line_tactics",
                          "mates", "i16", "str", "u8"})
    if file == "src/chess/line_tactics.rs":
        permitted.add("serde_json")  # Root round-trip in the inline test
    if paths - permitted:
        raise SystemExit(f"{file} acquired unapproved paths: {paths - permitted}")


def consumers(folder, suffixes, pattern):
    return {str(p) for p in Path(folder).rglob("*") if p.suffix in suffixes
            and re.search(pattern, p.read_text())}


require(consumers("src", {".rs"}, r'\b(tactic_lesson|tactic_explanation|chess::evidence|ReadTacticExplanation)\b'),
        {"src/main.rs", "src/application.rs", "src/db/interactive.rs", "src/tactic_lesson.rs",
         "src/db/interactive/tactic_explanation.rs"}, "native explanation users")
# Track the evidence types separately, including grouped or multiline imports.
require(consumers("src", {".rs"}, r'\bProofBudget\b|\bevidence\s*::|::\s*evidence\b'
                                  r'|\buse\s+[^;]*?::[^;]*?\bevidence\b'),
        {"src/chess/limit.rs", "src/chess/evidence.rs", "src/chess/evidence/tests.rs",
         "src/tactic_lesson.rs", "src/db/interactive/tactic_explanation.rs"}, "proof users")
require(consumers("ui/src", {".js", ".jsx"}, r'tactic_lesson\.js|tactic_explanation\.jsx|tactics/explanations/'),
        {"ui/src/tactic_explanation.jsx", "ui/src/puzzle_play.jsx", "ui/src/study.jsx"}, "board consumers")
