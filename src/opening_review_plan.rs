//! Legal authored opening occurrences. Only background preparation visits routes.
use crate::chess;
use anyhow::Result;
use pgn_reader::shakmaty::Position;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

pub const ROUTES: usize = 32;
pub const CLAIMS: usize = 6;
pub const MOVE_BYTES: usize = 5;

#[derive(Debug)]
pub struct Expired;
impl std::fmt::Display for Expired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Opening route preparation expired")
    }
}
impl std::error::Error for Expired {}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Step {
    pub ply: usize,
    pub card: String,
    pub fen: String,
    pub movement: String,
    pub opponent: Option<String>,
    pub availability: i64,
    pub schedule: i64,
    pub answers: Vec<String>,
    pub role: Role,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Scheduled,
    Recall,
    Rehearsal,
    Teach,
    Replay,
}

// Schema-32 runs already issued keep this shape and their original roles.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Segment {
    pub repertoire: String,
    pub line: String,
    pub color: String,
    pub start_at: usize,
    pub steps: Vec<Step>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Arrival {
    pub fen: String,
    pub movement: String,
}

pub struct Route {
    pub revision: i64,
    pub repertoire: String,
    pub key: String,
    pub color: String,
    pub start_at: usize,
    pub route: chess::Route,
}

pub struct Reply {
    pub card: String,
    pub answers: Vec<String>,
    pub availability: i64,
    pub schedule: i64,
}

pub type Replies = HashMap<(String, String), Reply>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Fact {
    pub step: Step,
    pub identity: String,
    pub guard: Option<String>,
}

pub struct Occurrence {
    pub fact: Fact,
    pub card: Option<String>,
    pub matches: bool,
    pub teaches: bool,
}

pub struct Projection {
    pub revision: i64,
    pub repertoire: String,
    pub line: String,
    pub color: String,
    pub arrival: Option<Arrival>,
    pub positions: Vec<Occurrence>,
    pub root_position: String,
    pub moves: Vec<u8>,
}

pub fn compile(route: Route, replies: &Replies) -> Result<Projection> {
    let mut arrival = None;
    let mut positions: Vec<Occurrence> = Vec::new();
    let root_position = chess::position_id(&chess::position(&route.route.fen)?);
    let mut moves = Vec::with_capacity(route.route.moves.len() * MOVE_BYTES);
    chess::visit_route(&route.route, |ply, board, movement| {
        let movement = chess::uci(movement);
        moves.extend(movement.as_bytes());
        moves.resize((ply + 1) * MOVE_BYTES, 0);
        if chess::color_name(board.turn()) != route.color {
            if let Some(previous) = positions.last_mut() {
                previous.fact.step.opponent = Some(movement);
            } else {
                arrival = Some(Arrival {
                    fen: chess::fen(board),
                    movement,
                });
            }
            return Ok(());
        }
        let position = chess::position_id(board);
        let reply = replies.get(&(route.repertoire.clone(), position.clone()));
        let matching = reply.filter(|reply| reply.answers.contains(&movement));
        let identity = matching.map_or_else(
            || chess::id(&["opening setup", &route.repertoire, &position, &movement]),
            |reply| reply.card.clone(),
        );
        positions.push(Occurrence {
            fact: Fact {
                identity,
                guard: reply.map(|reply| reply.card.clone()),
                step: Step {
                    ply,
                    card: matching.map(|reply| reply.card.clone()).unwrap_or_default(),
                    fen: chess::fen(board),
                    answers: matching
                        .map(|reply| reply.answers.clone())
                        .unwrap_or_else(|| vec![movement.clone()]),
                    movement,
                    opponent: None,
                    availability: matching.map_or(0, |reply| reply.availability),
                    schedule: matching.map_or(0, |reply| reply.schedule),
                    role: Role::Rehearsal,
                },
            },
            card: reply.map(|reply| reply.card.clone()),
            matches: matching.is_some(),
            teaches: matching.is_some() && ply >= route.start_at,
        });
        Ok(())
    })?;
    Ok(Projection {
        revision: route.revision,
        repertoire: route.repertoire,
        line: route.key,
        color: route.color,
        arrival,
        positions,
        root_position,
        moves,
    })
}

/// Queue supplies only membership facts from the addressed route and its
/// current Study day. Parents here are still unintroduced.
pub struct WorkAt {
    pub ordinal: usize,
    pub card: String,
    pub due: bool,
    pub blocks: bool,
    pub parents: Option<Vec<String>>,
    pub contextual: bool,
}

pub struct Work {
    pub targets: BTreeMap<usize, Role>,
}

impl Work {
    pub fn through_last_target(&self) -> usize {
        self.targets
            .last_key_value()
            .expect("Work includes its anchor")
            .0
            + 1
    }
}

pub fn choose(
    anchor: &str,
    expected: Role,
    opening: impl IntoIterator<Item = WorkAt>,
) -> Option<Work> {
    let mut accepted = HashSet::new();
    let mut found = false;
    let mut targets = BTreeMap::new();
    for step in opening {
        if step.blocks {
            break;
        }
        if accepted.contains(&step.card) {
            continue;
        }
        let role = if step.due {
            Role::Scheduled
        } else if step
            .parents
            .is_some_and(|parents| parents.iter().all(|parent| accepted.contains(parent)))
        {
            Role::Teach
        } else {
            if step.contextual {
                continue;
            }
            // An unintroduced or otherwise unsafe connecting move is not
            // permission to ask for blind practice. Keep only work reached
            // before that boundary; an unreached anchor uses its direct view.
            break;
        };
        found |= step.card == anchor && role == expected;
        accepted.insert(step.card);
        targets.insert(step.ordinal, role);
    }
    found.then_some(Work { targets })
}
