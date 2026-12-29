"""Stop accidental expansion of the optional explanation's dependencies.

These source checks complement the SQL, router and mounted consumer tests.
"""
from pathlib import Path
import re


def require(actual, allowed, site):
    if actual != allowed:
        raise SystemExit(f"{site} changed its dependencies, review {actual ^ allowed}")


for name, imports in {
    "tactic_lesson.js": {"chess.js", "./arrow_presentation.js"},
    "tactic_explanation.jsx": {"react", "./api.js", "./tactic_lesson.js"},
}.items():
    source = Path("ui/src", name).read_text()
    require(set(re.findall(r'(?m)^import .*?(?:from|import)\s+["\']([^"\']+)', source)), imports, name)
    if re.search(r'\b(fetch|XMLHttpRequest|localStorage|sessionStorage|document|window|require|import\s*\()', source):
        raise SystemExit(f"{name} acquired an ambient capability")
    if name.endswith("jsx"):
        bridge = re.findall(r'import\s*{([^{}]+)}\s*from "./api.js"', source)
        require({item.strip() for block in bridge for item in block.split(",")},
                {"visibleRead", "readViewWithRetry"}, name)


for file in ["src/tactic_lesson.rs", "src/chess/evidence.rs", "src/chess/limit.rs",
             "src/chess/forks.rs", "src/chess/mates.rs", "src/chess/exchanges.rs",
             "src/chess/line_tactics.rs"]:
    source = Path(file).read_text().split("#[cfg(test)]")[0]
    roots = set(re.findall(r'\buse\s+(\w+)::', source))
    allowed = {"super", "anyhow", "std", "pgn_reader", "serde"}
    if file == "src/tactic_lesson.rs":
        allowed = {"crate", "serde"}
        source = source.replace("use crate::chess::evidence::{Contrast, Evidence, Frame, Pattern};", "")
    if roots - allowed or re.search(r'\b(crate|rusqlite|tokio|reqwest|axum|fs|process|net|thread)::|super::super', source):
        raise SystemExit(f"{file} must remain a pure value consumer")


def consumers(folder, suffixes, pattern):
    return {str(p) for p in Path(folder).rglob("*") if p.suffix in suffixes
            and re.search(pattern, p.read_text())}


require(consumers("src", {".rs"}, r'\b(tactic_lesson|tactic_explanation|chess::evidence|ReadTacticExplanation)\b'),
        {"src/main.rs", "src/application.rs", "src/db/interactive.rs", "src/tactic_lesson.rs",
         "src/db/interactive/tactic_explanation.rs"}, "native explanation users")
require(consumers("ui/src", {".js", ".jsx"}, r'tactic_lesson\.js|tactic_explanation\.jsx|tactics/explanations/'),
        {"ui/src/tactic_explanation.jsx", "ui/src/puzzle_play.jsx", "ui/src/study.jsx"}, "board consumers")
