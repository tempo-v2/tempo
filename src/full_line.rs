//! Full-line Study values and progression over immutable issued moves.
use crate::{
    chess::{self, Route},
    learning::Rating,
    study::{AnswerAction, Conflict, RepeatDisposition},
};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::Position;

use serde::{Deserialize, Serialize};

/// A source's opaque identity and immutable, Chess-validated solver route.
pub struct PublishedExercise {
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "read by new publisher registration")
    )]
    origin: ExerciseOrigin,
    key: String,
    version: String,
    route: Route,
    branches: Vec<Branch>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Branch {
    pub moves: Vec<String>,
    pub endings: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub checkmate_finish: bool,
}

fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Clone, Copy)]
enum ExerciseOrigin {
    Source,
    LegacyPack,
}

impl PublishedExercise {
    /// The publishing adapter supplies its stable namespace and its source-local key.
    /// Neither is a display label. Study consumes the qualified key as an opaque value.
    pub fn from_source(
        namespace: &str,
        local_key: &str,
        version: String,
        route: Route,
    ) -> Result<Self> {
        ensure!(
            !namespace.is_empty()
                && namespace
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "Invalid full-line source namespace"
        );
        ensure!(!local_key.is_empty(), "Missing full-line source-local key");
        Self::new(
            ExerciseOrigin::Source,
            format!("{namespace}:{local_key}"),
            version,
            route,
        )
    }

    /// Reserved for the historical pack adapter and its already published keys.
    pub fn from_legacy_pack(key: String, version: String, route: Route) -> Result<Self> {
        ensure!(
            key.len() == 5 && key.bytes().all(|b| b.is_ascii_alphanumeric()),
            "Invalid legacy pack key"
        );
        Self::new(ExerciseOrigin::LegacyPack, key, version, route)
    }

    fn new(origin: ExerciseOrigin, key: String, version: String, route: Route) -> Result<Self> {
        ensure!(!version.is_empty(), "Full-line version is missing");
        let route = chess::validate_solver_route(route)?;
        Ok(Self {
            origin,
            key,
            version,
            route,
            branches: Vec::new(),
        })
    }

    /// New publishers share a stable card namespace disjoint from legacy hash IDs.
    /// Historical pack enrollment keeps the card identity assigned by its adapter.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "new publisher registration is exercised by the Study consumer fixture"
        )
    )]
    pub fn study_card_id(&self) -> Result<String> {
        ensure!(
            matches!(self.origin, ExerciseOrigin::Source),
            "Historical pack cards enroll through first play"
        );
        Ok(format!("full-line:{}", chess::id(&[&self.key])))
    }

    pub fn with_branches(mut self, branches: Vec<Branch>) -> Result<Self> {
        ensure!(
            branches.len() <= 256
                && branches
                    .first()
                    .is_some_and(|branch| branch.moves == self.route.moves),
            "Invalid solution branches"
        );
        let mut starts = std::collections::HashSet::new();
        for branch in &branches {
            ensure!(
                matches!(branch.moves.len(), 1 | 3 | 5 | 7)
                    && starts.insert(&branch.moves[0])
                    && branch.endings.len() <= 8
                    && (branch.moves.len() > 1 || branch.endings.is_empty()),
                "Invalid branch moves"
            );
            let route = Route {
                fen: self.route.fen.clone(),
                moves: branch.moves.clone(),
            };
            chess::validate_solver_route(route.clone())?;
            let board = chess::board_at(&route, route.moves.len() - 1)?;
            if branch.checkmate_finish {
                ensure!(branch.endings.is_empty(), "Conflicting finish rules");
                let last = chess::parse_move(&board, branch.moves.last().unwrap())?;
                ensure!(
                    board.clone().play(last)?.is_checkmate(),
                    "Invalid mate finish"
                );
            }
            for ending in &branch.endings {
                let movement = chess::parse_move(&board, ending)?;
                ensure!(
                    chess::uci(movement) == *ending
                        && (movement.is_capture() || board.clone().play(movement)?.is_checkmate()),
                    "Invalid payoff move"
                );
            }
        }
        ensure!(
            serde_json::to_vec(&branches)?.len() <= 64 * 1024,
            "Solution branches exceed storage limit"
        );
        self.branches = branches;
        Ok(self)
    }

    pub fn branches(&self) -> &[Branch] {
        &self.branches
    }

    pub fn key(&self) -> &str {
        &self.key
    }
    pub fn version(&self) -> &str {
        &self.version
    }
    pub fn route(&self) -> &Route {
        &self.route
    }
}

pub struct InitialCard {
    pub id: String,
    pub title: String,
}

#[derive(Deserialize, Serialize)]
pub struct Move {
    pub dataset: String,
    pub play: i64,
    pub step: i64,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub played: Option<String>,
}
#[derive(Serialize, Deserialize)]
pub struct Outcome {
    pub rating: Rating,
    pub repeat: RepeatDisposition,
    pub due_day: Option<String>,
}
#[derive(Serialize, Deserialize)]
pub struct View {
    pub dataset: String,
    pub play: i64,
    pub puzzle: String,
    pub step: i64,
    pub mode: String,
    pub fen: String,
    pub color: String,
    pub legal: Vec<String>,
    pub last_move: Option<String>,
    pub result: Option<Outcome>,
    pub solution: Option<Route>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payoff: Option<bool>,
}

#[derive(Serialize)]
pub struct MoveReply {
    #[serde(flatten)]
    pub view: View,
    pub before_fen: String,
}

#[derive(Clone, Copy)]
pub enum Surface {
    Tactics,
    Study,
}
pub struct Step {
    pub ply: usize,
    pub rating: Option<Rating>,
    pub final_move: Option<String>,
    pub branch: Option<String>,
}

pub fn advance(
    route: &Route,
    branches: &[Branch],
    pinned: Option<&str>,
    ply: usize,
    action: &AnswerAction,
) -> Result<Step> {
    use chess::{PuzzleEndings, PuzzleMove};
    let root = if ply == 0 { action.played() } else { pinned };
    let selected = root.and_then(|root| {
        branches
            .iter()
            .find(|line| line.moves.first().is_some_and(|movement| movement == root))
    });
    let alternate_route;
    let (route, endings) = if let Some(line) = selected {
        alternate_route = Route {
            fen: route.fen.clone(),
            moves: line.moves.clone(),
        };
        let endings = if line.checkmate_finish {
            PuzzleEndings::Checkmate
        } else {
            PuzzleEndings::Certified(&line.endings)
        };
        (&alternate_route, endings)
    } else if branches.is_empty() {
        (route, PuzzleEndings::LegacyMate)
    } else {
        (route, PuzzleEndings::Certified(&[]))
    };
    let (ply, rating, final_move) =
        match chess::score_puzzle_move_with_endings(route, ply, action.played(), endings)? {
            PuzzleMove::Illegal => return Err(Conflict::IllegalMove.into()),
            PuzzleMove::Again => (ply, Some(Rating::Again), None),
            PuzzleMove::Continue { ply } => (ply, None, None),
            PuzzleMove::Solved { ply, alternate } => (ply, Some(Rating::Good), alternate),
        };
    Ok(Step {
        ply,
        rating,
        final_move,
        branch: selected.and(root).map(str::to_owned),
    })
}
