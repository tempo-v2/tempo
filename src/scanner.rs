use crate::{chess, game_ir::Mainline};
use anyhow::Result;
use pgn_reader::shakmaty::{Chess, Color, Move, Position, san::SanPlus};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, time::Instant};

#[derive(Debug, Serialize, Deserialize)]
pub enum Observation {
    Mate(MateFinding),
    MateAuditClear {
        ply: usize,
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
    Capture {
        ply: usize,
        position: String,
        fen: String,
        played: String,
        captures: Vec<String>,
    },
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
        (Detector::Capture, 1) => Ok(|decision, _| Ok(capture(decision).into_iter().collect())),
        (Detector::Fork, 1) => Ok(forks),
        _ => anyhow::bail!("unsupported tactic detector version"),
    }
}

impl Detector {
    pub fn current_version(self) -> i64 {
        match self {
            Self::Repertoire => REPERTOIRE_VERSION,
            Self::Capture | Self::Fork | Self::Mate => 1,
        }
    }

    pub fn job(self, archive: bool) -> &'static str {
        match (self, archive) {
            (Self::Repertoire, true) => "compare_all",
            (Self::Capture, true) => "capture_all",
            (Self::Repertoire, false) => "compare_new",
            (Self::Capture, false) => "capture_new",
            (Self::Fork, true) => "fork_all",
            (Self::Fork, false) => "fork_new",
            (Self::Mate, true) => "mate_all",
            (Self::Mate, false) => "mate_new",
        }
    }

    pub fn from_job(operation: &str) -> Option<(Self, bool)> {
        match operation {
            "compare_all" => Some((Self::Repertoire, true)),
            "capture_all" => Some((Self::Capture, true)),
            "compare_new" => Some((Self::Repertoire, false)),
            "capture_new" => Some((Self::Capture, false)),
            "fork_all" => Some((Self::Fork, true)),
            "fork_new" => Some((Self::Fork, false)),
            "mate_all" | "mate_backfill" => Some((Self::Mate, true)),
            "mate_new" | "mate_audit" => Some((Self::Mate, false)),
            _ => None,
        }
    }

    pub fn accepts(self, observation: &Observation) -> bool {
        matches!(
            (self, observation),
            (Self::Repertoire, Observation::Repertoire { .. })
                | (Self::Capture, Observation::Capture { .. })
                | (Self::Fork, Observation::Fork { .. })
                | (
                    Self::Mate,
                    Observation::Mate(_) | Observation::MateAuditClear { .. }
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

pub fn capture(decision: &Decision) -> Option<Observation> {
    let captures = chess::missed_captures(&decision.board, decision.played);
    (!captures.is_empty()).then(|| Observation::Capture {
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

pub(crate) fn scan_mates(
    decisions: Vec<Decision>,
    audit: &BTreeSet<usize>,
    deadline: Instant,
) -> Result<Vec<Observation>> {
    let mut covered = false;
    let mut findings = Vec::new();
    for decision in decisions {
        match chess::mates::prove(&decision.board, deadline)? {
            Some(proof) => {
                let missed = !proof.accepts(&decision.uci);
                findings.push(Observation::Mate(MateFinding {
                    ply: decision.ply,
                    position: decision.position,
                    fen: chess::fen(&decision.board),
                    played: decision.uci,
                    proof,
                    covered,
                }));
                covered |= missed;
            }
            None => {
                covered = false;
                if audit.contains(&decision.ply) {
                    findings.push(Observation::MateAuditClear { ply: decision.ply });
                }
            }
        }
    }
    Ok(findings)
}
