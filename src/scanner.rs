use crate::{chess, game_ir::Mainline};
use anyhow::Result;
use pgn_reader::shakmaty::{Chess, Color, Move, Position, san::SanPlus};
use serde::{Deserialize, Serialize};
use std::time::Instant;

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
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CaptureFinding {
    pub ply: usize,
    pub position: String,
    pub fen: String,
    pub played: String,
    pub captures: Vec<String>,
}

pub(crate) const CAPTURE_VERSION: i64 = 1;
pub(crate) const MATE_VERSION: i64 = 1;

pub(crate) struct VersionedCapture<'a> {
    pub version: i64,
    pub finding: &'a CaptureFinding,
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

pub const REPERTOIRE_VERSION: i64 = 2;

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
}

pub type TacticProgram = fn(&Decision, Instant) -> Result<Vec<Observation>>;

pub fn tactic_program(detector: Detector, version: i64) -> Result<TacticProgram> {
    match (detector, version) {
        (Detector::Capture, CAPTURE_VERSION) => Ok(|decision, _| {
            Ok(capture(decision)
                .map(Observation::Capture)
                .into_iter()
                .collect())
        }),
        (Detector::Fork, 1) => Ok(forks),
        _ => anyhow::bail!("unsupported tactic detector version"),
    }
}

impl Detector {
    pub fn current_version(self) -> i64 {
        match self {
            Self::Repertoire => REPERTOIRE_VERSION,
            Self::Capture => CAPTURE_VERSION,
            Self::Fork => 1,
            Self::Mate => MATE_VERSION,
        }
    }

    pub fn accepts(self, version: i64, observation: &Observation) -> bool {
        matches!(
            (self, version, observation),
            (Self::Repertoire, REPERTOIRE_VERSION, Observation::Repertoire { .. })
                | (Self::Capture, CAPTURE_VERSION, Observation::Capture(_))
                | (Self::Fork, 1, Observation::Fork { .. })
                | (
                    Self::Mate,
                    MATE_VERSION,
                    Observation::Mate(_) | Observation::NoShortMate { .. }
                )
        )
    }
}

pub struct Decision {
    pub ply: usize,
    pub position: String,
    board: Chess,
    played: Move,
    uci: String,
}

pub fn decisions(game: &Mainline, learner: Color) -> Result<Vec<Decision>> {
    let mut board = chess::position(game.start())?;
    let mut decisions = Vec::new();
    for (ply, uci) in game.moves().enumerate() {
        let played = chess::parse_move(&board, &uci)?;
        if board.turn() == learner {
            decisions.push(Decision {
                ply,
                position: chess::position_id(&board),
                board: board.clone(),
                played,
                uci,
            });
        }
        board.play_unchecked(played);
    }
    Ok(decisions)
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

fn forks(decision: &Decision, deadline: Instant) -> Result<Vec<Observation>> {
    let mut findings = Vec::new();
    let roots = chess::forks::roots(&decision.board, deadline)?;
    if !roots.is_empty() {
        findings.push(Observation::Fork {
            ply: decision.ply,
            position: decision.position.clone(),
            fen: chess::fen(&decision.board),
            played: decision.uci.clone(),
            roots,
        });
    }
    Ok(findings)
}

pub(crate) fn scan_mates(decisions: &[Decision], deadline: Instant) -> Result<Vec<Observation>> {
    let mut covered = false;
    let mut findings = Vec::new();
    for decision in decisions {
        match chess::mates::prove(&decision.board, deadline)? {
            Some(proof) => {
                let missed = !proof.accepts(&decision.uci);
                findings.push(Observation::Mate(MateFinding {
                    ply: decision.ply,
                    position: decision.position.clone(),
                    fen: chess::fen(&decision.board),
                    played: decision.uci.clone(),
                    proof,
                    covered,
                }));
                covered |= missed;
            }
            None => {
                covered = false;
                findings.push(Observation::NoShortMate {
                    ply: decision.ply,
                    capture: None,
                });
            }
        }
    }
    Ok(findings)
}
