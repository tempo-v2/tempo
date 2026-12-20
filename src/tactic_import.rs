//! Authored puzzle intake and verification of the solver start.
use crate::{catalog, chess, opening_engine, tactic_worker_protocol as wire};
use anyhow::{Context, Result, ensure};
use pgn_reader::{SanPlus, shakmaty::Position};
use reqwest::Url;
use serde::{Deserialize, Serialize, Serializer, ser::SerializeMap};
use serde_json::{Value, json};
use std::{collections::BTreeMap, io::{self, Read, Write}, time::Duration};
use tokio::time::Instant;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    GenericPgn,
    ChessComPuzzle,
    LichessPgn,
}

impl Format {
    fn first_move_is_setup(self) -> bool {
        matches!(self, Self::ChessComPuzzle)
    }
}

#[derive(Deserialize, Serialize)]
pub struct OptionsInput {
    pub pgn: String,
    pub puzzle_url: Option<String>,
}

#[derive(Deserialize)]
pub struct PreviewInput {
    #[serde(flatten)]
    pub source: OptionsInput,
    #[serde(default)]
    pub include_starts: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupDefault {
    MainLineParity,
}

#[derive(Deserialize, Serialize)]
pub struct Input {
    #[serde(flatten)]
    pub source: OptionsInput,
    pub name: Option<String>,
    pub format: Option<Format>,
    pub first_move_is_setup: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setup_default: Option<SetupDefault>,
}

#[derive(Serialize)]
pub struct Options {
    pub format: Format,
    pub source_url: Option<String>,
}

#[derive(Serialize)]
pub struct StartOptions {
    #[serde(flatten)]
    options: Options,
    starts: Vec<PreviewStart>,
    inferred_setup: bool,
}

#[derive(Serialize)]
struct PreviewStart {
    setup: bool,
    fen: String,
    solver: &'static str,
    setup_san: Option<String>,
}

pub const MAX_PGN: usize = 1024 * 1024;
pub const VERIFICATION_TIME: Duration = Duration::from_millis(1500);
pub const DELIVERY_TIME: Duration = Duration::from_secs(2);
const POLICY: &str = "authored-start-v1";

pub struct Prepared {
    plan: catalog::TacticPlan,
    source_url: Option<String>,
    decision_id: String,
    decision: String,
}

// Preserve the existing JSON field order and decision identity while encoding
// expanded branches directly, without building a second tree of their moves.
struct Decision<'a> {
    fields: &'a serde_json::Map<String, Value>,
    branches: Option<&'a [chess::Route]>,
}

impl Serialize for Decision<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.fields.len()))?;
        for (key, value) in self.fields {
            match self.branches {
                Some(branches) if key == "original_branches" => map.serialize_entry(key, branches)?,
                _ => map.serialize_entry(key, value)?,
            }
        }
        map.end()
    }
}

struct DecisionOutput<'a> {
    bytes: Vec<u8>,
    next_check: usize,
    stopped: &'a dyn Fn() -> bool,
}

impl Write for DecisionOutput<'_> {
    fn write(&mut self, value: &[u8]) -> io::Result<usize> {
        if self.bytes.len() >= self.next_check {
            if (self.stopped)() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            self.next_check = self.bytes.len() + 4096;
        }
        if value.len() > MAX_PGN - self.bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Import provenance exceeds the 1 MiB publication limit.",
            ));
        }
        self.bytes.extend_from_slice(value);
        Ok(value.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Prepared {
    fn new(
        plan: catalog::TacticPlan,
        source_url: Option<String>,
        decision: Value,
        capture_request: Option<&str>,
    ) -> Result<Self> {
        Self::new_before(plan, source_url, decision, capture_request, None, &|| false)
    }

    fn new_before(
        plan: catalog::TacticPlan,
        source_url: Option<String>,
        mut decision: Value,
        capture_request: Option<&str>,
        branches: Option<&[chess::Route]>,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Self> {
        decision["normalized_id"] = json!(plan.id());
        decision["source_url"] = json!(source_url);
        decision["capture_request"] = json!(capture_request);
        let mut output = DecisionOutput { bytes: Vec::new(), next_check: 0, stopped };
        serde_json::to_writer(&mut output, &Decision {
            fields: decision.as_object().context("Expected tactic decision fields")?,
            branches,
        })?;
        ensure!(!stopped(), crate::writer::Unavailable);
        let decision = String::from_utf8(output.bytes)?;
        let decision_id = blake3::hash(decision.as_bytes()).to_hex().to_string();
        Ok(Self {
            plan,
            source_url,
            decision_id,
            decision,
        })
    }

    pub(crate) fn card_id(&self) -> &str {
        self.plan.id()
    }

    pub fn publish(&self, db: &rusqlite::Transaction<'_>) -> Result<catalog::Tactic> {
        self.publish_intake(db, catalog::AuthoredTacticIntake::Import)
    }

    pub(crate) fn publish_intake(
        &self,
        db: &rusqlite::Transaction<'_>,
        intake: catalog::AuthoredTacticIntake,
    ) -> Result<catalog::Tactic> {
        let puzzle = catalog::apply_authored_tactic_intake(
            db,
            &self.plan,
            self.source_url.as_deref(),
            intake,
        )?;
        db.execute(
            "INSERT INTO tactic_import_provenance(card_id,decision_id,decision) VALUES (?1,?2,?3)
             ON CONFLICT(card_id,decision_id) DO NOTHING",
            rusqlite::params![puzzle.id, self.decision_id, self.decision],
        )?;
        Ok(puzzle)
    }
}

pub(crate) fn apply_authored(
    db: &mut rusqlite::Connection,
    prepared: &Prepared,
) -> Result<catalog::Tactic> {
    let tx = db.transaction()?;
    let puzzle = prepared.publish(&tx)?;
    tx.commit()?;
    Ok(puzzle)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Verified,
    SetupMismatch,
    InvalidSolution,
    Inconclusive,
    Unavailable,
}

#[derive(Debug, Serialize)]
pub struct Rejection {
    pub verdict: Verdict,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proposed: Option<Start>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<Start>,
}

impl Rejection {
    fn new(verdict: Verdict, reason: impl Into<String>) -> Self {
        Self {
            verdict,
            reason: reason.into(),
            proposed: None,
            current: None,
        }
    }

    pub fn invalid(error: anyhow::Error) -> Self {
        Self::new(Verdict::InvalidSolution, error.to_string())
    }

    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self::new(Verdict::Unavailable, reason)
    }

    pub fn code(&self) -> &'static str {
        match self.verdict {
            Verdict::SetupMismatch => "capture_setup_mismatch",
            Verdict::InvalidSolution => "capture_invalid",
            Verdict::Inconclusive => "capture_inconclusive",
            Verdict::Unavailable => "capture_verification_unavailable",
            Verdict::Verified => unreachable!("verified is not a rejection"),
        }
    }
}

impl std::fmt::Display for Rejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for Rejection {}

#[derive(Clone, Debug, Serialize)]
pub struct Start {
    pub setup: bool,
    pub fen: String,
    pub solver: &'static str,
    pub move_uci: String,
}

struct Interpretation {
    start: Start,
    route: chess::Route,
    answers: Vec<String>,
    solver_mated: bool,
}

pub struct Parsed {
    name: String,
    detected: Options,
    explicit_format: Option<Format>,
    explicit_setup: Option<bool>,
    selected: Option<bool>,
    link_default: bool,
    inferred_setup: Option<bool>,
    source_route: chess::Route,
    branches: Vec<chess::Route>,
    h0: Interpretation,
    h1: Option<Interpretation>,
}

pub struct Verification {
    setup: bool,
    evidence: [Option<Coverage>; 2],
}

#[derive(Debug, Serialize)]
struct Coverage {
    engine: String,
    depth: u8,
    roots: usize,
    best: wire::Root,
    authored: Vec<wire::Root>,
}

enum Quality {
    Near,
    DecisiveLoss,
    Unclear,
}

pub fn lichess_id(text: &str) -> bool {
    text.len() == 5 && text.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn study_id(text: &str) -> bool {
    text.len() == 8 && text.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn source(text: &str) -> Option<Options> {
    let text = text.trim();
    if text.len() > 2048 {
        return None;
    }
    let mut url = Url::parse(text).ok()?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return None;
    }
    let mut path = url.path_segments()?;
    let format = match (url.host_str()?, path.next()?, path.next()?, path.next()) {
        ("www.chess.com", "puzzles", "problem", Some(id))
            if path.next().is_none()
                && !id.is_empty()
                && id.bytes().all(|b| b.is_ascii_digit()) =>
        {
            Format::ChessComPuzzle
        }
        ("lichess.org", "training", id, None) if lichess_id(id) => Format::LichessPgn,
        ("lichess.org", "study", study, Some(chapter))
            if path.next().is_none() && study_id(study) && study_id(chapter) =>
        {
            Format::LichessPgn
        }
        _ => return None,
    };
    url.set_query(None);
    url.set_fragment(None);
    Some(Options {
        format,
        source_url: Some(url.into()),
    })
}

fn resolve(tags: &BTreeMap<String, String>, field: Option<&str>) -> Options {
    [
        field,
        tags.get("Link").map(String::as_str),
        tags.get("Site").map(String::as_str),
        tags.get("ChapterURL").map(String::as_str),
    ]
    .into_iter()
    .flatten()
    .find_map(source)
    .unwrap_or(Options {
        format: Format::GenericPgn,
        source_url: None,
    })
}

/// Inspect the first record's tags without parsing moves or opening the catalog.
pub fn options(pgn: impl Read, puzzle_url: Option<&str>) -> Result<Options> {
    Ok(resolve(&chess::read_pgn_tags(pgn)?, puzzle_url))
}

pub fn start_options(
    input: &OptionsInput,
    deadline: std::time::Instant,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Result<StartOptions> {
    let puzzle = chess::parse_tactic_pgn_controlled(&input.pgn, Some(deadline), Some(cancelled))?;
    let options = resolve(&puzzle.tags, input.puzzle_url.as_deref());
    let mut starts = Vec::with_capacity(2);
    for setup in [false, true] {
        let Some(start) = solver_start(&puzzle.main, setup)? else {
            continue;
        };
        let setup_san = if setup {
            let before = chess::position(&puzzle.main.fen)?;
            let movement = chess::parse_move(&before, &puzzle.main.moves[0])?;
            Some(SanPlus::from_move(before, movement).to_string())
        } else {
            None
        };
        starts.push(PreviewStart {
            setup,
            fen: start.fen,
            solver: start.solver,
            setup_san,
        });
    }
    Ok(StartOptions {
        options,
        starts,
        inferred_setup: setup_from_main_line(&puzzle.main),
    })
}

fn setup_from_main_line(main: &chess::Route) -> bool {
    // Legal plies alternate. A complete solution normally ends on the solver's move.
    main.moves.len().is_multiple_of(2)
}

pub fn ensure_pgn_size(pgn: &str) -> Result<()> {
    ensure!(pgn.len() <= MAX_PGN, "PGN exceeds 1 MiB");
    Ok(())
}

fn solver_mated(route: &chess::Route) -> Result<bool> {
    let solver = chess::position(&route.fen)?.turn();
    let final_position = chess::board_at(route, route.moves.len())?;
    Ok(final_position.turn() == solver && final_position.is_checkmate())
}

fn solver_start(main: &chess::Route, setup: bool) -> Result<Option<Start>> {
    let skip = usize::from(setup);
    let Some(movement) = main.moves.get(skip) else {
        return Ok(None);
    };
    let board = chess::board_at(main, skip)?;
    Ok(Some(Start {
        setup,
        fen: chess::fen(&board),
        solver: chess::color_name(board.turn()),
        move_uci: movement.clone(),
    }))
}

fn interpretation(
    main: &chess::Route,
    branches: &[chess::Route],
    setup: bool,
) -> Result<Option<Interpretation>> {
    interpretation_before(main, branches, setup, None, None)
}

fn interpretation_before(
    main: &chess::Route,
    branches: &[chess::Route],
    setup: bool,
    deadline: Option<std::time::Instant>,
    cancelled: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Option<Interpretation>> {
    chess::check_pgn_deadline(deadline, cancelled)?;
    let Some(start) = solver_start(main, setup)? else {
        return Ok(None);
    };
    let skip = usize::from(setup);
    let fen = start.fen.clone();
    let route = chess::Route {
        fen: fen.clone(),
        moves: main.moves[skip..].to_vec(),
    };
    let mut answers = vec![route.moves[0].clone()];
    let mut mated = solver_mated(&route)?;
    for branch in branches {
        chess::check_pgn_deadline(deadline, cancelled)?;
        let Some(moves) = branch.moves.strip_prefix(&main.moves[..skip]) else {
            continue;
        };
        if let Some(first) = moves.first() {
            answers.push(first.clone());
            mated |= solver_mated(&chess::Route {
                fen: fen.clone(),
                moves: moves.to_vec(),
            })?;
        }
    }
    answers.sort();
    answers.dedup();
    Ok(Some(Interpretation {
        start,
        route,
        answers,
        solver_mated: mated,
    }))
}

/// The legacy HTTP authoring and CLI inputs default to solver-first. A detected
/// link remains provenance and a backlink on those surfaces.
#[cfg(test)]
fn parse(input: Input, legacy: bool) -> Result<Parsed> {
    parse_before(input, legacy, None, None)
}

pub(crate) fn parse_before(
    input: Input,
    legacy: bool,
    deadline: Option<std::time::Instant>,
    cancelled: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Parsed> {
    ensure_pgn_size(&input.source.pgn)?;
    let puzzle = chess::parse_tactic_pgn_controlled(&input.source.pgn, deadline, cancelled)?;
    let detected = resolve(&puzzle.tags, input.source.puzzle_url.as_deref());
    let format = input.format.unwrap_or(if legacy {
        Format::GenericPgn
    } else {
        detected.format
    });
    let requires_solver_choice = puzzle.main.moves.len() == 1
        && (matches!(detected.format, Format::GenericPgn) || matches!(format, Format::GenericPgn));
    let apply_format = legacy
        || (!requires_solver_choice
            && (input.format.is_some() || !matches!(detected.format, Format::GenericPgn)));
    let inferred_setup = match (legacy, input.first_move_is_setup, input.setup_default) {
        (false, None, Some(SetupDefault::MainLineParity)) => {
            Some(setup_from_main_line(&puzzle.main))
        }
        _ => None,
    };
    let selected = input
        .first_move_is_setup
        .or(inferred_setup)
        .or_else(|| apply_format.then(|| format.first_move_is_setup()));
    // A PGN backlink can be retained on an already trimmed export. Use the
    // detected convention as a proposal unless the score evidence separates it.
    let link_default = !legacy
        && inferred_setup.is_none()
        && input.first_move_is_setup.is_none()
        && input.format.is_none()
        && !matches!(detected.format, Format::GenericPgn);
    let default_name = match detected.source_url.as_deref() {
        Some(url) if matches!(detected.format, Format::ChessComPuzzle) => {
            format!(
                "Chess.com puzzle {}",
                url.rsplit('/').next().unwrap_or_default()
            )
        }
        Some(url) if url.starts_with("https://lichess.org/training/") => {
            format!(
                "Lichess puzzle {}",
                url.rsplit('/').next().unwrap_or_default()
            )
        }
        _ => puzzle
            .tags
            .get("ChapterName")
            .and_then(|name| catalog::name(name).ok())
            .unwrap_or("Captured puzzle")
            .to_owned(),
    };
    let name = match input.name.as_deref().filter(|name| !name.trim().is_empty()) {
        Some(name) => catalog::name(name)?.to_owned(),
        None if legacy => anyhow::bail!("Enter a puzzle name."),
        None => default_name,
    };
    // Only an older command that selected the Lichess format explicitly can
    // retain its main-line-only convention. Source links remain provenance.
    let solver_branches = if matches!(input.format, Some(Format::LichessPgn))
        && input.first_move_is_setup.is_none()
        && input.setup_default.is_none()
    {
        &[][..]
    } else {
        &puzzle.variations
    };
    let h0 = interpretation_before(&puzzle.main, solver_branches, false, deadline, cancelled)?
        .context("A puzzle needs a solution move.")?;
    let h1 = interpretation_before(&puzzle.main, solver_branches, true, deadline, cancelled)?;
    Ok(Parsed {
        name,
        detected,
        explicit_format: input.format,
        explicit_setup: input.first_move_is_setup,
        selected,
        link_default,
        inferred_setup,
        source_route: puzzle.main,
        branches: puzzle.variations,
        h0,
        h1,
    })
}

fn compare(best: wire::Score, candidate: wire::Score, side: wire::Side) -> Quality {
    use wire::Score::{Centipawns, Mate};
    match (best, candidate) {
        (Centipawns { .. }, Centipawns { .. }) => {
            let loss = best.order(side).1 - candidate.order(side).1;
            if loss <= 30 {
                Quality::Near
            } else if loss >= 300 {
                Quality::DecisiveLoss
            } else {
                Quality::Unclear
            }
        }
        (
            Mate {
                winner: best_winner,
                ..
            },
            Mate {
                winner: candidate_winner,
                ..
            },
        ) if best_winner == candidate_winner => {
            if best.order(side).1 - candidate.order(side).1 <= 2 {
                Quality::Near
            } else {
                Quality::Unclear
            }
        }
        (best, Mate { winner, .. }) if winner != side && best.order(side).0 >= 0 => {
            Quality::DecisiveLoss
        }
        _ => Quality::Unclear,
    }
}

fn verification_failure(reply: wire::QuickRootsReply) -> Rejection {
    use wire::QuickRootsReply::*;
    match reply {
        Busy {} => Rejection::unavailable("Puzzle verification is busy. Retry the same draft."),
        TimedOut {} => {
            Rejection::unavailable("Puzzle verification timed out. Retry the same draft.")
        }
        Unavailable {} => {
            Rejection::unavailable("Stockfish verification is unavailable. Retry the same draft.")
        }
        Incomplete {} | Malformed {} | Invalid {} | Evaluated { .. } => Rejection::new(
            Verdict::Inconclusive,
            "Stockfish did not return complete, comparable evidence. Review the start or retry.",
        ),
    }
}

fn coverage(start: &Interpretation, reply: wire::QuickRootsReply) -> Result<Coverage, Rejection> {
    let wire::QuickRootsReply::Evaluated {
        engine,
        depth,
        lines,
    } = reply
    else {
        return Err(verification_failure(reply));
    };
    let invalid = || {
        Rejection::new(
            Verdict::Inconclusive,
            "Stockfish did not return a complete, exact root comparison.",
        )
    };
    if !(wire::QUICK_MIN_DEPTH..=wire::QUICK_MAX_DEPTH).contains(&depth)
        || engine.is_empty()
        || engine.len() > 128
    {
        return Err(invalid());
    }
    let board = chess::position(&start.route.fen).map_err(Rejection::invalid)?;
    let mut lines = opening_engine::rank_roots(&board, lines).map_err(|_| invalid())?;
    let roots = lines.len();
    let best = lines.remove(0);
    let mut authored = Vec::new();
    if start.answers.contains(&best.first_move) {
        authored.push(wire::Root {
            first_move: best.first_move.clone(),
            score: best.score,
        });
    }
    authored.extend(
        lines
            .into_iter()
            .filter(|root| start.answers.contains(&root.first_move)),
    );
    if authored.len() != start.answers.len() {
        return Err(invalid());
    }
    Ok(Coverage {
        engine,
        depth,
        roots,
        best,
        authored,
    })
}

fn quality(start: &Interpretation, evidence: &Coverage, all: bool) -> Quality {
    let side = if start.start.solver == "white" {
        wire::Side::White
    } else {
        wire::Side::Black
    };
    let mut roots = evidence
        .authored
        .iter()
        .filter(|root| all || root.first_move == start.start.move_uci);
    if roots.clone().all(|root| {
        matches!(
            compare(evidence.best.score, root.score, side),
            Quality::Near
        )
    }) {
        Quality::Near
    } else if roots.any(|root| {
        matches!(
            compare(evidence.best.score, root.score, side),
            Quality::DecisiveLoss
        )
    }) {
        Quality::DecisiveLoss
    } else {
        Quality::Unclear
    }
}

impl Parsed {
    pub(crate) fn title_for_unchanged_route(&self, route: &chess::Route) -> Option<&str> {
        // The editor exports the published main route. Preserve any existing
        // alternatives, and treat newly submitted variations as a content edit.
        (self.source_route == *route && self.branches.is_empty()).then_some(self.name.as_str())
    }

    fn candidate(&self, setup: bool) -> Option<&Interpretation> {
        if setup {
            self.h1.as_ref()
        } else {
            Some(&self.h0)
        }
    }

    fn validate_selected(&self) -> Result<(), Rejection> {
        if self.selected.is_none() && self.h0.solver_mated {
            let proposed = self.h1.as_ref().filter(|other| !other.solver_mated);
            let mut rejection = if proposed.is_some() {
                Rejection::new(
                    Verdict::SetupMismatch,
                    "The original start ends by checkmating its solver. Review the proposed setup move.",
                )
            } else {
                Rejection::new(
                    Verdict::InvalidSolution,
                    "The authored route checkmates its solver.",
                )
            };
            rejection.current = Some(self.h0.start.clone());
            rejection.proposed = proposed.map(|other| other.start.clone());
            return Err(rejection);
        }
        if self.selected.is_none() && self.h1.is_none() {
            return Err(Rejection::new(
                Verdict::Inconclusive,
                "Confirm that the solver plays the first move.",
            ));
        }
        if let Some(setup) = self.selected {
            let Some(start) = self.candidate(setup) else {
                let mut rejection = if self.link_default {
                    Rejection::new(
                        Verdict::SetupMismatch,
                        "The linked format expects a setup move, but this PGN has only one move. Review the solver-first start.",
                    )
                } else {
                    Rejection::new(
                        Verdict::InvalidSolution,
                        "A puzzle needs a solver move after setup.",
                    )
                };
                if self.link_default {
                    rejection.proposed = Some(self.h0.start.clone());
                }
                return Err(rejection);
            };
            if start.solver_mated {
                let mut rejection = Rejection::new(
                    Verdict::InvalidSolution,
                    "The authored route ends by checkmating the selected solver.",
                );
                rejection.current = Some(start.start.clone());
                rejection.proposed = self
                    .candidate(!setup)
                    .filter(|other| !other.solver_mated)
                    .map(|other| other.start.clone());
                return Err(rejection);
            }
        }
        Ok(())
    }

    fn decide(&self, evidence: [Option<Coverage>; 2]) -> Result<Verification, Rejection> {
        let near = |setup| {
            self.candidate(setup)
                .zip(evidence[usize::from(setup)].as_ref())
                .is_some_and(|(start, result)| {
                    !start.solver_mated && matches!(quality(start, result, true), Quality::Near)
                })
        };
        let losing = |setup| {
            self.candidate(setup)
                .zip(evidence[usize::from(setup)].as_ref())
                .is_some_and(|(start, result)| {
                    start.solver_mated
                        || matches!(quality(start, result, false), Quality::DecisiveLoss)
                })
        };
        if self.h0.solver_mated && self.h1.is_none() {
            return Err(Rejection::new(
                Verdict::InvalidSolution,
                "The authored route checkmates its solver.",
            ));
        }
        let mismatch = |setup| {
            let start = self.candidate(setup).expect("compared alternate start");
            Rejection {
                verdict: Verdict::SetupMismatch,
                reason: format!(
                    "The other start has stronger evidence. {} would solve with {}. Review the setup choice.",
                    start.start.solver, start.start.move_uci
                ),
                proposed: Some(start.start.clone()),
                current: self.candidate(!setup).map(|other| other.start.clone()),
            }
        };
        let setup = match self.selected {
            Some(setup)
                if near(setup)
                    && (!(self.link_default || self.inferred_setup.is_some())
                        || self.candidate(!setup).is_none()
                        || losing(!setup)) =>
            {
                setup
            }
            Some(setup) if losing(setup) && near(!setup) => return Err(mismatch(!setup)),
            None if losing(false) && near(true) => return Err(mismatch(true)),
            None if near(false)
                && losing(true)
                && evidence[0].as_ref().is_some_and(|row| row.roots > 1) =>
            {
                false
            }
            Some(setup) if near(setup) => {
                return Err(Rejection::new(
                    Verdict::Inconclusive,
                    "Set Puzzle start in Import options to confirm which side solves, then save again.",
                ));
            }
            _ => {
                return Err(Rejection::new(
                    Verdict::Inconclusive,
                    "The solver start could not be verified. Review the setup choice or supply a clearer solution.",
                ));
            }
        };
        Ok(Verification { setup, evidence })
    }

    pub async fn check(
        &self,
        endpoint: Option<&opening_engine::VerificationEndpoint>,
        deadline: Instant,
    ) -> Result<Verification, Rejection> {
        self.check_with_engine(
            |fen| opening_engine::quick_roots(endpoint, fen, deadline),
            |fens| opening_engine::quick_root_pair(endpoint, fens, deadline),
        )
        .await
    }

    async fn check_with_engine<RootReply, PairReply>(
        &self,
        roots: impl Fn(String) -> RootReply,
        pair: impl Fn([String; 2]) -> PairReply,
    ) -> Result<Verification, Rejection>
    where
        RootReply: Future<Output = wire::QuickRootsReply>,
        PairReply: Future<Output = Result<[wire::QuickRootsReply; 2], wire::QuickRootsReply>>,
    {
        self.validate_selected()?;
        let evidence = if let Some(setup) = self.explicit_setup {
            let start = self.candidate(setup).expect("validated explicit start");
            let selected = coverage(start, roots(start.route.fen.clone()).await)?;
            let mut evidence = [None, None];
            // Only a decisive loss on the main move can support an alternate proposal.
            if matches!(quality(start, &selected, false), Quality::DecisiveLoss)
                && let Some(other) = self.candidate(!setup).filter(|other| !other.solver_mated)
            {
                evidence[usize::from(!setup)] =
                    Some(coverage(other, roots(other.route.fen.clone()).await)?);
            }
            evidence[usize::from(setup)] = Some(selected);
            evidence
        } else if let Some(second) = &self.h1 {
            let fens = [self.h0.route.fen.clone(), second.route.fen.clone()];
            let [first, last] = pair(fens).await.map_err(verification_failure)?;
            [
                Some(coverage(&self.h0, first)?),
                Some(coverage(second, last)?),
            ]
        } else {
            let first = roots(self.h0.route.fen.clone()).await;
            [Some(coverage(&self.h0, first)?), None]
        };
        self.decide(evidence)
    }

    pub(crate) fn prepared_before(
        self,
        verified: Verification,
        capture_request: Option<&str>,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Prepared> {
        ensure!(!stopped(), crate::writer::Unavailable);
        let start = self
            .candidate(verified.setup)
            .expect("verified interpretation");
        let plan = prepare_catalog(&self.name, &start.route, &start.answers)?;
        let selected_start = start.start.clone();
        let mut decision = json!({
                "verdict": Verdict::Verified, "policy": POLICY,
                "original_route": self.source_route, "original_branches": null,
                "detected_format": self.detected.format, "explicit_format": self.explicit_format,
                "explicit_setup": self.explicit_setup, "selected_setup": self.selected,
                "link_default": self.link_default,
                "applied_setup": usize::from(verified.setup),
                "whole_route_legal": true, "solver_start_verified": true,
                "whole_solution_engine_checked": false,
                "start": selected_start, "evidence": verified.evidence
        });
        if let Some(setup) = self.inferred_setup {
            decision["setup_default"] = json!(SetupDefault::MainLineParity);
            decision["inferred_setup"] = json!(setup);
        }
        Prepared::new_before(
            plan,
            self.detected.source_url,
            decision,
            capture_request,
            Some(&self.branches),
            stopped,
        )
    }
}

fn prepare_catalog(
    name: &str,
    route: &chess::Route,
    answers: &[String],
) -> Result<catalog::TacticPlan> {
    catalog::prepare_tactic(catalog::TacticInput {
        name,
        route,
        answers,
        source: None,
    })
}

fn provider_route_matches(route: &chess::Route, original: &chess::Route) -> Result<bool> {
    let Some((setup, solution)) = original.moves.split_first() else {
        return Ok(false);
    };
    let mut before = chess::position(&original.fen)?;
    let setup = chess::parse_move(&before, setup)?;
    before.play_unchecked(setup);
    Ok(solution == route.moves && chess::fen(&before) == route.fen)
}

/// The official structured provider supplies a checked setup ply and the complete
/// solver route. Its verification claim is structural and has zero engine coverage.
pub fn prepare_lichess_provider(
    name: &str,
    route: &chess::Route,
    original: &chess::Route,
    source_url: String,
    capture_request: &str,
) -> Result<Prepared> {
    ensure!(
        provider_route_matches(route, original)?,
        "Provider provenance does not match its normalized route."
    );
    let first = route.moves.first().context("Missing provider solution")?;
    ensure!(
        !solver_mated(route)?,
        "The Lichess route checkmates its solver."
    );
    Prepared::new(
        prepare_catalog(name, route, std::slice::from_ref(first))?,
        Some(source_url),
        json!({
            "verdict": Verdict::Verified, "policy": "lichess-provider-start-v1",
            "detected_format": Format::LichessPgn,
            "original_route": original, "applied_setup": 1,
            "whole_route_legal": true, "solver_start_verified": true,
            "start": interpretation(route, &[], false)?.context("Missing provider solution")?.start,
            "whole_solution_engine_checked": false,
            "evidence": []
        }),
        Some(capture_request),
    )
}

/// Reconstruct the exact normalized publication from a retained import decision.
pub(crate) fn matches_retained_decision(
    id: &str,
    route: &chess::Route,
    answers: &[String],
    solver: &str,
    decision_id: &str,
    encoded: &str,
) -> Option<Value> {
    if blake3::hash(encoded.as_bytes()).to_hex().as_str() != decision_id {
        return None;
    }
    let decision: Value = serde_json::from_str(encoded).ok()?;
    let policy = decision["policy"].as_str()?;
    let original: chess::Route = serde_json::from_value(decision["original_route"].clone()).ok()?;
    let setup = match decision["applied_setup"].as_u64()? {
        0 => false,
        1 => true,
        _ => return None,
    };
    let matches = match policy {
        POLICY => {
            let format = decision["explicit_format"]
                .as_str()
                .unwrap_or(decision["detected_format"].as_str()?);
            // Legacy generic imports may have a backlink with a provider format.
            // Try both actual ingress representations and require exact answers below.
            let branches =
                serde_json::from_value::<Vec<chess::Route>>(decision["original_branches"].clone())
                    .ok()?;
            let matches = |branches| {
                interpretation(&original, branches, setup)
                    .ok()
                    .flatten()
                    .is_some_and(|candidate| {
                        candidate.route == *route
                            && candidate.answers == answers
                            && !candidate.solver_mated
                    })
            };
            matches(&branches) || (format == "lichess_pgn" && matches(&[]))
        }
        "lichess-provider-start-v1" if setup => {
            provider_route_matches(route, &original).ok()?
                && route
                    .moves
                    .first()
                    .is_some_and(|first| answers == std::slice::from_ref(first))
                && !solver_mated(route).ok()?
        }
        _ => return None,
    };
    (matches
        && decision["normalized_id"] == id
        && decision["verdict"] == "verified"
        && decision["solver_start_verified"] == true
        && decision["whole_route_legal"] == true
        && decision["start"]["fen"] == route.fen
        && decision["start"]["solver"] == solver
        && route
            .moves
            .first()
            .is_some_and(|first| decision["start"]["move_uci"] == *first))
    .then_some(decision)
}

pub async fn audit_route(
    route: &chess::Route,
    answers: &[String],
    endpoint: Option<&opening_engine::Endpoint>,
) -> Result<Value> {
    let mut h0 = interpretation(route, &[], false)?.context("Missing original solution")?;
    for answer in answers {
        let board = chess::position(&h0.route.fen)?;
        let answer = chess::uci(chess::parse_move(&board, answer)?);
        if !h0.answers.contains(&answer) {
            h0.answers.push(answer);
        }
    }
    let h1 = interpretation(route, &[], true)?;
    let parsed = Parsed {
        name: String::new(),
        detected: Options {
            format: Format::GenericPgn,
            source_url: None,
        },
        explicit_format: None,
        explicit_setup: None,
        selected: None,
        link_default: false,
        inferred_setup: None,
        source_route: route.clone(),
        branches: vec![],
        h0,
        h1,
    };
    // Audit keeps completed evidence even if the companion fails on the next start.
    // Capture can request the pair because publication needs both results.
    let deadline = Instant::now() + VERIFICATION_TIME;
    let mut evidence = [None, None];
    let mut failure = None;
    let mut engine_outcome = None;
    for (start, slot) in [Some(&parsed.h0), parsed.h1.as_ref()]
        .into_iter()
        .zip(&mut evidence)
    {
        let Some(start) = start else { break };
        let reply = opening_engine::audit_roots(endpoint, start.route.fen.clone(), deadline).await;
        let outcome = match &reply {
            wire::QuickRootsReply::Busy {} => "busy",
            wire::QuickRootsReply::TimedOut {} => "timeout",
            wire::QuickRootsReply::Unavailable {} => "unavailable",
            wire::QuickRootsReply::Malformed {} => "malformed",
            wire::QuickRootsReply::Invalid {} => "invalid",
            wire::QuickRootsReply::Incomplete {} => "incomplete",
            wire::QuickRootsReply::Evaluated { depth, .. } if *depth < wire::QUICK_MIN_DEPTH => {
                "shallow"
            }
            wire::QuickRootsReply::Evaluated { .. } => "incomplete_comparison",
        };
        match coverage(start, reply) {
            Ok(result) => *slot = Some(result),
            Err(error) => {
                engine_outcome = Some(outcome);
                failure = Some(error);
                break;
            }
        }
    }
    let report = json!({
        "policy": POLICY, "whole_route_legal": true, "whole_solution_engine_checked": false,
        "current": parsed.h0.start, "current_solver_checkmated": parsed.h0.solver_mated,
        "alternative": parsed.h1.as_ref().map(|start| &start.start),
        "evidence": evidence, "engine_outcome": engine_outcome,
    });
    let mut report = report;
    match failure.map_or_else(|| parsed.decide(evidence), Err) {
        Ok(_) => report["verdict"] = json!(Verdict::Verified),
        Err(error) => {
            report["verdict"] = json!(error.verdict);
            report["reason"] = json!(error.reason);
        }
    }
    Ok(report)
}

#[cfg(test)]
pub(crate) fn fixture(input: Input) -> Result<Prepared> {
    parse(input, false)?.verified_fixture()
}

#[cfg(test)]
impl Parsed {
    pub(crate) fn verified_fixture(self) -> Result<Prepared> {
        self.prepared_before(
            Verification {
                setup: false,
                evidence: [None, None],
            },
            None,
            &|| false,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire::{Score, Side};

    fn input(pgn: &str, choice: Option<bool>) -> Input {
        Input {
            source: OptionsInput {
                pgn: pgn.to_owned(),
                puzzle_url: None,
            },
            name: Some("Exercise".into()),
            format: None,
            first_move_is_setup: choice,
            setup_default: None,
        }
    }

    #[test]
    fn post_verification_provenance_stops_during_encoding_and_keeps_receipt_bytes() -> Result<()> {
        use std::cell::Cell;

        // Preserve a sizable authored branch list. The main line and every
        // variation are parsed by the same path as a capture request.
        let pgn = format!("1. e4 {} *", "(1. d4) ".repeat(512));
        let verified = || Verification { setup: false, evidence: [None, None] };
        let checks = Cell::new(0);
        let stop_during_encoding = || {
            checks.set(checks.get() + 1);
            // Pass admission and the first serializer checkpoint before
            // stopping on the first completed output interval.
            checks.get() >= 3
        };
        let cancelled = parse(input(&pgn, Some(false)), false)?
            .prepared_before(verified(), Some("fixture-request"), &stop_during_encoding);
        assert!(matches!(
            cancelled,
            Err(error) if error.downcast_ref::<serde_json::Error>()
                .and_then(serde_json::Error::io_error_kind) == Some(io::ErrorKind::TimedOut)
        ));

        let parsed = parse(input(&pgn, Some(false)), false)?;
        let original_branches = serde_json::to_value(&parsed.branches)?;
        let saved = parsed.prepared_before(verified(), Some("fixture-request"), &|| false)?;
        let decoded: Value = serde_json::from_str(&saved.decision)?;
        assert_eq!(decoded["original_branches"], original_branches);
        assert_eq!(decoded["capture_request"], "fixture-request");
        assert_eq!(serde_json::to_string(&decoded)?, saved.decision);
        assert_eq!(blake3::hash(saved.decision.as_bytes()).to_hex().as_str(), saved.decision_id);
        Ok(())
    }

    fn exact_reply(
        start: &Interpretation,
        white: impl Fn(&str) -> i32,
    ) -> Result<wire::QuickRootsReply> {
        let board = chess::position(&start.route.fen)?;
        let lines = chess::legal(&board)
            .into_iter()
            .map(|first_move| {
                let score = Score::Centipawns {
                    white: white(&first_move),
                };
                wire::Root { first_move, score }
            })
            .collect();
        Ok(wire::QuickRootsReply::Evaluated {
            engine: "Stockfish fixture".into(),
            depth: 9,
            lines,
        })
    }

    fn complete(start: &Interpretation, white: impl Fn(&str) -> i32) -> Result<Coverage> {
        Ok(coverage(start, exact_reply(start, white)?)?)
    }

    #[test]
    fn provider_start_provenance_must_match_the_entire_published_route() -> Result<()> {
        let source = chess::parse_tactic_pgn("1. e4 e5 2. Nf3 Nc6 *")?.main;
        let corrected = chess::Route {
            fen: chess::fen(&chess::board_at(&source, 1)?),
            moves: source.moves[1..].to_vec(),
        };
        let prepare = |route: &chess::Route| {
            prepare_lichess_provider(
                "Provider puzzle",
                route,
                &source,
                "https://lichess.org/training/Ab123".into(),
                "00000000-0000-4000-8000-000000000001",
            )
        };
        assert!(prepare(&corrected).is_ok());
        let mut wrong = corrected;
        wrong.moves[2] = "g8f6".into();
        assert!(prepare(&wrong).is_err());
        Ok(())
    }

    #[test]
    fn decision_requires_evidence_for_orientation_and_accepts_equivalent_answers() -> Result<()> {
        let pgn = "1. e4 (1. d4) e5 2. Nf3 *";
        let auto = parse(input(pgn, None), false)?;
        let alternatives = || -> Result<[Option<Coverage>; 2]> {
            Ok([
                Some(complete(&auto.h0, |root| match root {
                    "e2e4" => 12,
                    "d2d4" => 9,
                    _ => -18,
                })?),
                Some(complete(auto.h1.as_ref().unwrap(), |_| 0)?),
            ])
        };
        assert!(matches!(
            auto.decide(alternatives()?),
            Err(Rejection {
                verdict: Verdict::Inconclusive,
                ..
            })
        ));
        let explicit = parse(input(pgn, Some(false)), false)?;
        assert!(!explicit.decide(alternatives()?)?.setup);
        let setup = parse(input(pgn, Some(true)), false)?;
        assert!(setup.decide(alternatives()?)?.setup);
        assert_eq!(setup.h1.unwrap().route.moves, ["e7e5", "g1f3"]);
        assert_eq!(explicit.h0.route.moves, ["e2e4", "e7e5", "g1f3"]);
        Ok(())
    }

    #[test]
    fn a_backlink_cannot_turn_an_ambiguous_trimmed_route_into_a_setup_route() -> Result<()> {
        let pgn = r#"[Link "https://www.chess.com/puzzles/problem/42"]

1. e4 e5 2. Nf3 *"#;
        let automatic = parse(input(pgn, None), false)?;
        assert_eq!(automatic.selected, Some(true));
        let alternatives = || -> Result<[Option<Coverage>; 2]> {
            Ok([
                Some(complete(&automatic.h0, |_| 0)?),
                Some(complete(automatic.h1.as_ref().unwrap(), |_| 0)?),
            ])
        };
        assert!(matches!(
            automatic.decide(alternatives()?),
            Err(Rejection {
                verdict: Verdict::Inconclusive,
                ..
            })
        ));
        let explicit = parse(input(pgn, Some(false)), false)?;
        assert!(!explicit.decide(alternatives()?)?.setup);
        Ok(())
    }

    const FORK_WITH_FINAL_REPLY: &str = r#"[FEN "8/1P3ppk/4p2p/P2p4/1q3P2/4QKP1/2r2P1P/5R2 b - - 0 1"]
[Link "https://www.chess.com/puzzles/problem/3156182"]

1... Qxb7 2. Qd3+ f5 3. Qxc2 d4+ 4. Ke2 Qb5+ 5. Qd3 *"#;

    #[tokio::test]
    async fn confirmed_fork_uses_selected_evidence_when_automatic_needs_both_starts() -> Result<()> {
        use std::{cell::Cell, future::ready};

        let mut automatic = input(FORK_WITH_FINAL_REPLY, None);
        automatic.setup_default = Some(SetupDefault::MainLineParity);
        let inferred = parse(automatic, false)?;
        let white = inferred.candidate(true).unwrap();
        let black = &inferred.h0;
        let selected = || exact_reply(white, |root| if root == "e3d3" { 283 } else { 0 }).unwrap();
        let no_single = |_| -> std::future::Ready<_> { panic!("automatic needs both positions") };
        let rejection = inferred
            .check_with_engine(no_single, |fens| {
                assert_eq!(fens, [black.route.fen.clone(), white.route.fen.clone()]);
                let alternate = exact_reply(black, |root| match root {
                    "c2c3" => -10,
                    "b4b7" => 249,
                    _ => 100,
                })
                .unwrap();
                ready(Ok([alternate, selected()]))
            })
            .await
            .err()
            .context("Expected inconclusive automatic verification")?;
        assert_eq!(rejection.verdict, Verdict::Inconclusive);
        assert!(rejection.reason.contains("Set Puzzle start in Import options"));

        let paired_unavailable = |_| ready(Err(wire::QuickRootsReply::Unavailable {}));
        let blocked = inferred.check_with_engine(no_single, paired_unavailable).await;
        assert!(matches!(
            blocked,
            Err(Rejection { verdict: Verdict::Unavailable, .. })
        ));

        let confirmed = parse(input(FORK_WITH_FINAL_REPLY, Some(true)), false)?;
        let calls = Cell::new(0);
        let verified = confirmed
            .check_with_engine(
                |fen| {
                    assert_eq!(fen, white.route.fen);
                    calls.set(calls.get() + 1);
                    ready(selected())
                },
                paired_unavailable,
            )
            .await?;
        assert_eq!(calls.get(), 1);
        let prepared = confirmed.prepared_before(verified, None, &|| false)?;
        let decision: Value = serde_json::from_str(&prepared.decision)?;
        assert_eq!(decision["start"]["solver"], "white");
        assert_eq!(decision["start"]["move_uci"], "e3d3");
        assert_eq!(decision["applied_setup"], 1);
        assert!(decision["evidence"][0].is_null());
        assert!(decision["evidence"][1].is_object());
        Ok(())
    }

    #[tokio::test]
    async fn confirmed_start_only_compares_an_alternate_after_a_decisive_main_loss() -> Result<()> {
        use std::{cell::Cell, future::ready};

        let parsed = parse(input(FORK_WITH_FINAL_REPLY, Some(false)), false)?;
        let calls = Cell::new(0);
        let no_pair = |_| -> std::future::Ready<_> { panic!("confirmed starts request positions separately") };
        let rejected = parsed
            .check_with_engine(
                |fen| {
                    let step = calls.get();
                    calls.set(step + 1);
                    assert!(step < 2);
                    let start = parsed.candidate(step == 1).unwrap();
                    assert_eq!(fen, start.route.fen);
                    ready(exact_reply(start, |root| {
                        if root == "b4b7" { 400 } else { 0 }
                    }).unwrap())
                },
                no_pair,
            )
            .await
            .err()
            .context("Expected a suggestion that needs a new confirmation")?;
        assert_eq!(calls.get(), 2);
        assert_eq!(rejected.verdict, Verdict::SetupMismatch);
        assert_eq!(rejected.current.unwrap().move_uci, "b4b7");
        assert_eq!(rejected.proposed.unwrap().move_uci, "e3d3");

        let with_branch = parse(input("1. e4 (1. d4) e5 *", Some(false)), false)?;
        let declined = with_branch
            .check_with_engine(
                |fen| {
                    assert_eq!(fen, with_branch.h0.route.fen);
                    ready(exact_reply(&with_branch.h0, |root| {
                        if root == "d2d4" { -400 } else { 0 }
                    }).unwrap())
                },
                no_pair,
            )
            .await;
        assert!(matches!(
            declined,
            Err(Rejection { verdict: Verdict::Inconclusive, .. })
        ));

        let incomplete = with_branch
            .check_with_engine(
                |fen| {
                    assert_eq!(fen, with_branch.h0.route.fen);
                    ready(wire::QuickRootsReply::Incomplete {})
                },
                no_pair,
            )
            .await;
        assert!(matches!(
            incomplete,
            Err(Rejection { verdict: Verdict::Inconclusive, .. })
        ));
        Ok(())
    }

    #[test]
    fn a_legal_sacrifice_and_a_final_opponent_reply_do_not_invalidate_orientation() -> Result<()> {
        let sacrifice = chess::parse_tactic_pgn(
            "1. e4 e5 2. Nf3 Nc6 3. Bc4 d6 4. Nc3 Bg4 5. Nxe5 Bxd1 6. Bxf7+ Ke7 7. Nd5# *",
        )?;
        let fen = chess::fen(&chess::board_at(&sacrifice.main, 8)?);
        let parsed = parse(
            input(
                &format!("[FEN \"{fen}\"]\n\n5. Nxe5 Bxd1 6. Bxf7+ Ke7 7. Nd5# *"),
                Some(false),
            ),
            false,
        )?;
        parsed.validate_selected()?;
        assert_eq!(parsed.h0.start.move_uci, "f3e5");
        assert!(!parsed.h0.solver_mated);
        let mut overridden = input("1. e4 e5 *", Some(false));
        overridden.setup_default = Some(SetupDefault::MainLineParity);
        let ordinary = parse(overridden, false)?;
        assert_eq!(ordinary.selected, Some(false));
        assert_eq!(ordinary.inferred_setup, None);
        ordinary.validate_selected()?;
        assert_eq!(ordinary.h0.route.moves.last().unwrap(), "e7e5");
        Ok(())
    }

    #[tokio::test]
    async fn terminal_mate_against_chosen_solver_fails_with_no_engine() -> Result<()> {
        let pgn = "[FEN \"rnbq1r2/1ppp2kp/3n4/3B4/pP6/N1PpB3/P6P/R3K1R1 b Q - 0 1\"]\n\n1... Kh8 2. Bd4+ Rf6 3. Bxf6+ Qxf6 4. Rg8# *";
        let parsed = parse(input(pgn, Some(false)), false)?;
        let verdict = parsed
            .check(None, Instant::now() + VERIFICATION_TIME)
            .await
            .err()
            .unwrap();
        assert_eq!(verdict.verdict, Verdict::InvalidSolution);
        assert_eq!(verdict.current.unwrap().solver, "black");
        assert_eq!(verdict.proposed.unwrap().move_uci, "e3d4");
        assert!(!parsed.h1.unwrap().solver_mated);
        Ok(())
    }

    #[test]
    fn score_comparison_respects_mover_perspective_and_mate_distance() {
        let cp = |white| Score::Centipawns { white };
        let mate = |winner, moves| Score::Mate { winner, moves };
        assert!(matches!(
            compare(cp(-60), cp(250), Side::Black),
            Quality::DecisiveLoss
        ));
        assert!(matches!(
            compare(cp(0), cp(-20), Side::White),
            Quality::Near
        ));
        assert!(matches!(
            compare(cp(0), mate(Side::Black, 3), Side::White),
            Quality::DecisiveLoss
        ));
        assert!(matches!(
            compare(mate(Side::Black, 6), mate(Side::Black, 4), Side::White),
            Quality::Near
        ));
        assert!(matches!(
            compare(mate(Side::White, 3), cp(200), Side::White),
            Quality::Unclear
        ));
    }

    #[test]
    fn no_incomplete_or_shallow_frame_can_verify() -> Result<()> {
        let parsed = parse(input("1. e4 *", Some(false)), false)?;
        let board = chess::position(&parsed.h0.route.fen)?;
        for (depth, count) in [(5, 20), (9, 19)] {
            let reply = wire::QuickRootsReply::Evaluated {
                engine: "Stockfish fixture".into(),
                depth,
                lines: chess::legal(&board)
                    .into_iter()
                    .take(count)
                    .map(|first_move| wire::Root {
                        first_move,
                        score: Score::Centipawns { white: 0 },
                    })
                    .collect(),
            };
            assert!(coverage(&parsed.h0, reply).is_err());
        }
        Ok(())
    }
}
