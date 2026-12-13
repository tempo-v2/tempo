use crate::{
    chess::{self, exchanges, line_tactics::{self, Family}},
    game_ir::Mainline,
};
use anyhow::{Context, Result, ensure};
use pgn_reader::shakmaty::{Chess, Color, Move, Position, san::SanPlus};
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Instant};

#[derive(Debug, Serialize, Deserialize)]
pub enum Observation {
    Mate(MateFinding),
    NoShortMate {
        ply: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        capture: Option<CaptureFinding>,
    },
    Repertoire {
        ply: usize,
        position: String,
        repertoire: String,
        answer_version: String,
        played: String,
    },
    Fork {
        ply: usize,
        position: String,
        fen: String,
        played: String,
        roots: Vec<chess::forks::ForkRoot>,
    },
    Capture(CaptureFinding),
    Material(LineFinding),
    Simple(SimpleFinding),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CaptureFinding {
    pub ply: usize,
    pub position: String,
    pub fen: String,
    pub played: String,
    pub captures: Vec<String>,
}

pub(crate) const CAPTURE_V1: i64 = 1;
pub(crate) const MATE_VERSION: i64 = 1;
pub(crate) const SHARED_MATE_VERSION: i64 = 2;
pub(crate) const SHARED_MATERIAL_VERSION: i64 = 2;

pub(crate) struct VersionedCapture<'a> {
    pub version: i64,
    pub finding: &'a CaptureFinding,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct LineFinding {
    pub ply: usize,
    pub position: String,
    pub fen: String,
    pub played: String,
    pub roots: Vec<line_tactics::Root>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct SimpleFinding {
    pub ply: usize,
    pub position: String,
    pub fen: String,
    pub played: String,
    pub legal: Vec<String>,
    pub captures: Vec<String>,
    pub forks: Vec<chess::forks::ForkRoot>,
    pub lines: Vec<line_tactics::Root>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exchange: Option<ExchangeCandidates>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ExchangeCandidates {
    pub start: String,
    pub history: Vec<String>,
    pub roots: Vec<ExchangeCandidate>,
    pub complete: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ExchangeCandidate {
    pub gain: i16,
    pub witness: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct MateFinding {
    pub ply: usize,
    pub position: String,
    pub fen: String,
    pub played: String,
    pub proof: chess::mates::Proof,
    pub covered: bool,
}

/// The authored reply supplied by Openings for one learner position.
pub enum AuthoredReply {
    Missing,
    Conflict,
    Unusable,
    Expected { uci: String, version: String },
}

const REPERTOIRE_V1: i64 = 1;
pub(crate) const REPERTOIRE_V2: i64 = 2;
pub const REPERTOIRE_VERSION: i64 = REPERTOIRE_V2;

#[derive(Serialize, Deserialize)]
pub struct RepertoireDecision {
    pub ply: usize,
    pub position: String,
    pub move_number: u32,
    pub played: MoveLabel,
    #[serde(flatten)]
    pub outcome: RepertoireOutcome,
}

#[derive(Serialize, Deserialize)]
pub struct MoveLabel {
    pub uci: String,
    pub san: String,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RepertoireOutcome {
    Followed {
        expected: MoveLabel,
        answer_version: String,
    },
    Differed {
        expected: MoveLabel,
        answer_version: String,
    },
    Unassessed {
        reason: Unassessed,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unassessed {
    NoReply,
    Conflict,
    Unusable,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Detector {
    Repertoire,
    Capture,
    Fork,
    Mate,
    Line(Family),
    Simple,
}

type Emit<'a> = &'a mut dyn FnMut(Observation) -> Result<()>;
pub(crate) type TacticProgram = fn(&[Decision], Instant, Emit<'_>) -> Result<()>;

pub(crate) struct TacticDetector {
    pub detector: Detector,
    pub key: &'static str,
    pub operations: [&'static str; 2],
    pub programs: &'static [(i64, TacticProgram)],
    pub admission: Admission,
}

#[derive(Clone, Copy)]
pub(crate) enum Admission {
    Current,
    Predecessor,
    Simplest,
}

pub(crate) fn admitted_tactics(unified: bool) -> impl Iterator<Item = Detector> {
    TACTIC_DETECTORS.iter().filter_map(move |item| {
        match item.admission {
            Admission::Current => true,
            Admission::Predecessor => !unified,
            Admission::Simplest => unified,
        }.then_some(item.detector)
    })
}

impl TacticDetector {
    pub fn operation(&self, archive: bool) -> &'static str {
        self.operations[usize::from(archive)]
    }
}

pub(crate) const TACTIC_DETECTORS: &[TacticDetector] = &[
    TacticDetector {
        detector: Detector::Capture,
        key: "capture",
        admission: Admission::Predecessor,
        operations: ["capture_new", "capture_all"],
        programs: &[(CAPTURE_V1, scan_captures)],
    },
    TacticDetector {
        detector: Detector::Fork,
        key: "fork",
        admission: Admission::Predecessor,
        operations: ["fork_new", "fork_all"],
        programs: &[(1, scan_forks)],
    },
    TacticDetector {
        detector: Detector::Mate,
        key: "mate",
        admission: Admission::Current,
        operations: ["mate_new", "mate_all"],
        programs: &[(SHARED_MATE_VERSION, scan_mates), (MATE_VERSION, scan_mates)],
    },
    TacticDetector {
        detector: Detector::Line(Family::Skewer),
        key: "skewer",
        admission: Admission::Predecessor,
        operations: ["skewer_new", "skewer_all"],
        programs: &[(1, |decisions, deadline, emit| {
            scan_lines(decisions, Family::Skewer, deadline, emit)
        })],
    },
    TacticDetector {
        detector: Detector::Line(Family::Pin),
        key: "pin",
        admission: Admission::Predecessor,
        operations: ["pin_new", "pin_all"],
        programs: &[(1, |decisions, deadline, emit| {
            scan_lines(decisions, Family::Pin, deadline, emit)
        })],
    },
    TacticDetector {
        detector: Detector::Line(Family::Discovery),
        key: "discovery",
        admission: Admission::Predecessor,
        operations: ["discovery_new", "discovery_all"],
        programs: &[(1, |decisions, deadline, emit| {
            scan_lines(decisions, Family::Discovery, deadline, emit)
        })],
    },
    TacticDetector {
        detector: Detector::Simple,
        key: "simple_tactics",
        admission: Admission::Simplest,
        operations: ["simple_tactics_new", "simple_tactics_all"],
        programs: &[(SHARED_MATERIAL_VERSION, scan_simple_exchanges), (1, scan_simple)],
    },
];

pub fn tactic_program(detector: Detector, version: i64) -> Result<TacticProgram> {
    detector
        .tactic()
        .and_then(|registered| registered.programs.iter().find(|(revision, _)| *revision == version))
        .map(|(_, scan)| *scan)
        .ok_or_else(|| anyhow::anyhow!("unsupported tactic detector version"))
}

impl Detector {
    pub(crate) fn tactic(self) -> Option<&'static TacticDetector> {
        TACTIC_DETECTORS.iter().find(|item| item.detector == self)
    }

    pub fn current_version(self) -> i64 {
        match self {
            Self::Repertoire => REPERTOIRE_VERSION,
            other => other.tactic().expect("registered tactic detector").programs[0].0,
        }
    }

    pub fn accepts(self, version: i64, observation: &Observation) -> bool {
        if self == Self::Repertoire {
            // The sealed mismatch codec outlives selection of the comparator
            // for new work. Both revisions use the same observation shape.
            return matches!(version, REPERTOIRE_V1 | REPERTOIRE_V2)
                && matches!(observation, Observation::Repertoire { .. });
        }
        tactic_program(self, version).is_ok()
            && match (self, observation) {
                (Self::Capture, Observation::Capture(_))
                | (Self::Simple, Observation::Simple(_))
                | (Self::Fork, Observation::Fork { .. })
                | (Self::Mate, Observation::Mate(_) | Observation::NoShortMate { .. }) => true,
                (Self::Line(family), Observation::Material(finding)) => {
                    !finding.roots.is_empty()
                        && finding.roots.iter().all(|root| root.kind.family() == family)
                }
                _ => false,
            }
    }
}

pub struct Decision {
    pub ply: usize,
    pub position: String,
    board: Chess,
    played: Move,
    uci: String,
    mainline: Arc<Mainline>,
}

pub fn decisions(game: &Mainline, learner: Color) -> Result<Vec<Decision>> {
    let mut board = chess::position(game.start())?;
    let mut decisions = Vec::new();
    let mainline = Arc::new(game.clone());
    for (ply, uci) in game.moves().enumerate() {
        let played = chess::parse_move(&board, &uci)?;
        if board.turn() == learner {
            decisions.push(Decision {
                ply,
                position: chess::position_id(&board),
                board: board.clone(),
                played,
                uci,
                mainline: Arc::clone(&mainline),
            });
        }
        board.play_unchecked(played);
    }
    Ok(decisions)
}

pub(crate) fn reprove_retained_mate(
    game: &Mainline, learner: Color, ply: usize, position: &str, distance: u8, deadline: Instant,
) -> Result<MateFinding> {
    let mut board = chess::position(game.start())?;
    let mut moves = game.moves();
    for movement in moves.by_ref().take(ply) {
        ensure!(Instant::now() < deadline, "Games turn timed out.");
        let played = chess::parse_move(&board, &movement)?;
        board.play_unchecked(played);
    }
    let archived = moves.next().ok_or_else(|| anyhow::anyhow!("Retained mate has no archived move"))?;
    ensure!(board.turn() == learner && chess::position_id(&board) == position, "Retained mate position changed");
    let played = chess::uci(chess::parse_move(&board, &archived).context("Retained mate archived move is illegal")?);
    let proof = chess::mates::prove(&board, deadline)?
        .ok_or_else(|| anyhow::anyhow!("Retained mate could not be proved"))?;
    ensure!(proof.distance == distance && !proof.accepts(&played), "Retained mate verdict differs");
    Ok(MateFinding { ply, position: position.to_owned(), fen: chess::fen(&board), played, proof, covered: false })
}

pub fn compare(decision: &Decision, reply: AuthoredReply) -> RepertoireDecision {
    let label = |uci, movement| MoveLabel {
        uci,
        san: SanPlus::from_move(decision.board.clone(), movement).to_string(),
    };
    let outcome = match reply {
        AuthoredReply::Missing => RepertoireOutcome::Unassessed {
            reason: Unassessed::NoReply,
        },
        AuthoredReply::Conflict => RepertoireOutcome::Unassessed {
            reason: Unassessed::Conflict,
        },
        AuthoredReply::Unusable => RepertoireOutcome::Unassessed {
            reason: Unassessed::Unusable,
        },
        AuthoredReply::Expected { uci, version } => {
            match chess::parse_move(&decision.board, &uci) {
                Ok(movement) if chess::uci(movement) == uci => {
                    let expected = label(uci, movement);
                    if expected.uci == decision.uci {
                        RepertoireOutcome::Followed {
                            expected,
                            answer_version: version,
                        }
                    } else {
                        RepertoireOutcome::Differed {
                            expected,
                            answer_version: version,
                        }
                    }
                }
                _ => RepertoireOutcome::Unassessed {
                    reason: Unassessed::Unusable,
                },
            }
        }
    };
    RepertoireDecision {
        ply: decision.ply,
        position: decision.position.clone(),
        move_number: decision.board.fullmoves().get(),
        played: label(decision.uci.clone(), decision.played),
        outcome,
    }
}

pub fn capture(decision: &Decision) -> Option<CaptureFinding> {
    let captures = chess::missed_captures(&decision.board, decision.played);
    (!captures.is_empty()).then(|| CaptureFinding {
        ply: decision.ply,
        position: decision.position.clone(),
        fen: chess::fen(&decision.board),
        played: decision.uci.clone(),
        captures,
    })
}

fn for_positions(
    decisions: &[Decision],
    deadline: Instant,
    emit: Emit<'_>,
    mut find: impl FnMut(&Decision) -> Result<Option<Observation>>,
) -> Result<()> {
    for decision in decisions {
        ensure!(Instant::now() < deadline, "Games turn timed out.");
        if let Some(finding) = find(decision)? {
            emit(finding)?;
        }
    }
    Ok(())
}

fn scan_captures(decisions: &[Decision], deadline: Instant, emit: Emit<'_>) -> Result<()> {
    for_positions(decisions, deadline, emit, |decision| {
        Ok(capture(decision).map(Observation::Capture))
    })
}

fn scan_forks(decisions: &[Decision], deadline: Instant, emit: Emit<'_>) -> Result<()> {
    for_positions(decisions, deadline, emit, |decision| {
        let roots = chess::forks::roots(&decision.board, deadline)?;
        Ok((!roots.is_empty()).then(|| Observation::Fork {
            ply: decision.ply,
            position: decision.position.clone(),
            fen: chess::fen(&decision.board),
            played: decision.uci.clone(),
            roots,
        }))
    })
}

fn scan_lines(decisions: &[Decision], family: Family, deadline: Instant, emit: Emit<'_>) -> Result<()> {
    for_positions(decisions, deadline, emit, |decision| {
        let roots = line_tactics::roots(&decision.board, family, deadline)?;
        Ok((!roots.is_empty()).then(|| Observation::Material(LineFinding {
            ply: decision.ply,
            position: decision.position.clone(),
            fen: chess::fen(&decision.board),
            played: decision.uci.clone(),
            roots,
        })))
    })
}

fn scan_simple(decisions: &[Decision], deadline: Instant, emit: Emit<'_>) -> Result<()> {
    scan_simple_material(decisions, deadline, emit, None)
}

fn scan_simple_exchanges(decisions: &[Decision], deadline: Instant, emit: Emit<'_>) -> Result<()> {
    let Some(first) = decisions.first() else { return Ok(()); };
    let mut history = ExchangeHistory {
        board: chess::position(first.mainline.start())?,
        start: first.mainline.start().to_owned(),
        moves: first.mainline.moves().collect(),
        offset: 0,
        cursor: 0,
    };
    scan_simple_material(decisions, deadline, emit, Some(&mut history))
}

fn scan_simple_material(
    decisions: &[Decision], deadline: Instant, emit: Emit<'_>, mut history: Option<&mut ExchangeHistory>,
) -> Result<()> {
    for_positions(decisions, deadline, emit, |decision| {
        let board = &decision.board;
        let captures = board.legal_moves().into_iter()
            .filter(|&movement| {
                chess::clean_piece_capture(board, movement)
                    && !board.clone().play(movement).expect("legal capture").is_stalemate()
            })
            .map(chess::uci).collect::<Vec<_>>();
        let forks = chess::forks::roots(board, deadline)?;
        let mut lines = Vec::new();
        for family in [Family::Pin, Family::Skewer, Family::Discovery] {
            lines.extend(line_tactics::roots(board, family, deadline)?);
        }
        let exchange = history.as_mut()
            .map(|history| exchange_candidates(decision, &captures, history, deadline))
            .transpose()?.flatten();
        Ok((!captures.is_empty() || !forks.is_empty() || !lines.is_empty() || exchange.is_some()).then(|| {
            let mut legal = chess::legal(board);
            legal.sort_unstable();
            Observation::Simple(SimpleFinding {
                legal,
                ply: decision.ply,
                position: decision.position.clone(),
                fen: chess::fen(board),
                played: decision.uci.clone(),
                captures,
                forks,
                lines,
                exchange,
            })
        }))
    })
}

struct ExchangeHistory {
    board: Chess,
    start: String,
    moves: Vec<String>,
    offset: usize,
    cursor: usize,
}

impl ExchangeHistory {
    fn advance(&mut self, ply: usize, deadline: Instant) -> Result<()> {
        for movement in &self.moves[self.cursor..ply] {
            ensure!(Instant::now() < deadline, "Games turn timed out.");
            let movement = chess::parse_move(&self.board, movement)?;
            let irreversible = self.board.is_irreversible(movement);
            self.board.play_unchecked(movement);
            self.cursor += 1;
            if irreversible {
                self.offset = self.cursor;
                self.start = chess::fen(&self.board);
            }
        }
        Ok(())
    }
}

fn exchange_candidates(
    decision: &Decision, clean_captures: &[String], history: &mut ExchangeHistory, deadline: Instant,
) -> Result<Option<ExchangeCandidates>> {
    let board = &decision.board;
    let mut captures = board.legal_moves();
    captures.retain(|movement| movement.is_capture());
    captures.sort_unstable_by_key(|&movement| chess::uci(movement));
    let mut budget = exchanges::Budget {
        plies: exchanges::MAX_PLIES,
        remaining: exchanges::MAX_NODES,
        deadline,
    };
    let mut roots = Vec::new();
    let mut complete = true;
    for movement in captures {
        if clean_captures.contains(&chess::uci(movement)) {
            continue;
        }
        match exchanges::evaluate(board, movement, &mut budget) {
            exchanges::Result::Settled { gain, moves } if gain >= 1 => {
                roots.push(ExchangeCandidate { gain, witness: moves });
            }
            exchanges::Result::Unresolved => complete = false,
            _ => {}
        }
    }
    if roots.is_empty() {
        return Ok(None);
    }
    history.advance(decision.ply, deadline)?;
    Ok(Some(ExchangeCandidates {
        start: history.start.clone(),
        history: history.moves[history.offset..decision.ply].to_vec(),
        roots,
        complete,
    }))
}

fn scan_mates(decisions: &[Decision], deadline: Instant, emit: Emit<'_>) -> Result<()> {
    let mut covered = false;
    for decision in decisions {
        ensure!(Instant::now() < deadline, "Games turn timed out.");
        match chess::mates::prove(&decision.board, deadline)? {
            Some(proof) => {
                let missed = !proof.accepts(&decision.uci);
                emit(Observation::Mate(MateFinding {
                    ply: decision.ply,
                    position: decision.position.clone(),
                    fen: chess::fen(&decision.board),
                    played: decision.uci.clone(),
                    proof,
                    covered,
                }))?;
                covered |= missed;
            }
            None => {
                covered = false;
                emit(Observation::NoShortMate {
                    ply: decision.ply,
                    capture: None,
                })?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exchange_revision_emits_standalone_candidates_with_reversible_history() -> Result<()> {
        let pgn = "[White \"Learner\"]\n[Black \"Opponent\"]\n[SetUp \"1\"]\n[FEN \"6k1/8/4p3/3r4/5N2/8/8/6K1 w - - 0 1\"]\n\n1. Kf1 Kf8 2. Kg1 1/2-1/2";
        let game = chess::parse_pgn(pgn, false, 1)?.remove(0)?;
        let decisions = decisions(&Mainline::validate(&game.main)?, Color::White)?;
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        let mut rows = Vec::new();
        let mut collect = |observation| {
            rows.push(observation);
            Ok(())
        };
        tactic_program(Detector::Simple, 2)?(&decisions, deadline, &mut collect)?;
        assert_eq!(rows.len(), 2);
        let Observation::Simple(first) = &rows[0] else { unreachable!() };
        assert!(first.captures.is_empty() && first.forks.is_empty() && first.lines.is_empty());
        let first = first.exchange.as_ref().context("exchange-only observation")?;
        assert!(first.complete);
        assert_eq!(first.roots[0].gain, 2);
        assert_eq!(first.roots[0].witness, ["f4d5", "e6d5"]);
        let Observation::Simple(second) = &rows[1] else { unreachable!() };
        let second = second.exchange.as_ref().context("retained history")?;
        assert_eq!(second.start, first.start);
        assert_eq!(second.history, ["g1f1", "g8f8"]);
        let mut old_count = 0;
        tactic_program(Detector::Simple, 1)?(&decisions[..1], deadline, &mut |_| {
            old_count += 1;
            Ok(())
        })?;
        assert_eq!(old_count, 0);
        assert_eq!(Detector::Simple.current_version(), SHARED_MATERIAL_VERSION);
        Ok(())
    }
}
