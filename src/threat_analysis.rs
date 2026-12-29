//! Disposable Stockfish evidence for consecutive hypothetical opposing turns.
use crate::http_result::{ApiError, ViewResult};
use crate::{chess, opening_engine, tactic_worker_protocol as wire};
use axum::{Json, response::IntoResponse};
use pgn_reader::{
    SanPlus,
    shakmaty::{Chess, Move, Position},
};
use tokio::time::Instant;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    fen: String,
}

#[derive(serde::Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Reply {
    Evaluated {
        steps: Vec<ThreatStep>,
        stop: Stop,
        depth: u8,
    },
    InCheck,
    Terminal,
    Busy,
    Unavailable,
}

// One visible request, one overall deadline, at most five pair searches.
const MAX_STEPS: usize = 5;
const DECISIVE_CP: i32 = 300;

#[derive(serde::Serialize)]
pub struct ThreatStep {
    uci: String,
    san: String,
    before: wire::Score,
    after: wire::Score,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stop {
    Decisive,
    InCheck,
    Terminal,
    Limit,
    Busy,
    Unavailable,
}

#[cfg(test)]
thread_local! {
    pub(super) static DISPATCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub async fn analyze(
    engine: Option<opening_engine::Endpoint>,
    request: Request,
    deadline: Instant,
) -> ViewResult {
    #[cfg(test)]
    DISPATCHES.set(DISPATCHES.get() + 1);
    let board = chess::strict_position(&request.fen);
    if Instant::now() >= deadline {
        return Ok(Json(Reply::Unavailable).into_response());
    }
    let board = board.map_err(|_| ApiError(anyhow::anyhow!("InvalidRequest")))?;
    let reply = match chess::position_after_pass(&board) {
        Err(chess::PassUnavailable::InCheck) => Reply::InCheck,
        Err(chess::PassUnavailable::Terminal) => Reply::Terminal,
        Err(chess::PassUnavailable::Invalid) => Reply::Unavailable,
        Ok(_) => match opening_engine::reserve_explicit(engine.as_ref(), deadline).await {
            Ok(turn) => sequence(board, deadline, |fens| opening_engine::threat_pair(&turn, fens, deadline)).await,
            Err(wire::QuickRootsReply::Busy {}) => Reply::Busy,
            Err(_) => Reply::Unavailable,
        },
    };
    let response = Json(&reply).into_response();
    if Instant::now() < deadline { return Ok(response); }
    // Only comparisons completed within the original budget may survive.
    Ok(Json(match reply {
        Reply::Evaluated { steps, depth, .. } => Reply::Evaluated { steps, depth, stop: Stop::Unavailable },
        _ => Reply::Unavailable,
    }).into_response())
}

async fn sequence<F, Fut>(mut board: Chess, deadline: Instant, mut compare: F) -> Reply
where
    F: FnMut([String; 2]) -> Fut,
    Fut: std::future::Future<Output = wire::ThreatPairReply>,
{
    let opponent = if board.turn().is_white() {
        wire::Side::Black
    } else {
        wire::Side::White
    };
    let mut steps = Vec::with_capacity(MAX_STEPS);
    let stop = loop {
        if Instant::now() >= deadline { break Stop::Unavailable; }
        let other = match chess::position_after_pass(&board) {
            Ok(other) => other,
            Err(reason) => {
                break match reason {
                    chess::PassUnavailable::InCheck => Stop::InCheck,
                    chess::PassUnavailable::Terminal => Stop::Terminal,
                    chess::PassUnavailable::Invalid => Stop::Unavailable,
                };
            }
        };
        let [before, after] = match compare([chess::fen(&board), chess::fen(&other)]).await {
            _ if Instant::now() >= deadline => break Stop::Unavailable,
            wire::ThreatPairReply::Evaluated { roots } => roots,
            wire::ThreatPairReply::Busy => break Stop::Busy,
            wire::ThreatPairReply::Unavailable => break Stop::Unavailable,
        };
        let (Some(_), Some(movement)) = (scored_move(&board, &before), scored_move(&other, &after))
        else {
            break Stop::Unavailable;
        };
        let san = SanPlus::from_move(other.clone(), movement).to_string();
        board = match other.play(movement) {
            Ok(next) => next,
            Err(_) => break Stop::Unavailable,
        };
        if Instant::now() >= deadline { break Stop::Unavailable; }
        steps.push(ThreatStep {
            uci: after.first_move,
            san,
            before: before.score,
            after: after.score,
        });
        if decisive(after.score, opponent) {
            break Stop::Decisive;
        }
        if board.is_game_over() {
            break Stop::Terminal;
        }
        if board.is_check() {
            break Stop::InCheck;
        }
        if steps.len() == MAX_STEPS {
            break Stop::Limit;
        }
    };
    if steps.is_empty() {
        match stop {
            Stop::InCheck => Reply::InCheck,
            Stop::Terminal => Reply::Terminal,
            Stop::Busy => Reply::Busy,
            _ => Reply::Unavailable,
        }
    } else {
        Reply::Evaluated {
            steps,
            stop,
            depth: wire::THREAT_DEPTH,
        }
    }
}

fn decisive(score: wire::Score, opponent: wire::Side) -> bool {
    match score {
        wire::Score::Centipawns { white } => match opponent {
            wire::Side::White => white >= DECISIVE_CP,
            wire::Side::Black => white <= -DECISIVE_CP,
        },
        wire::Score::Mate { winner, .. } => winner == opponent,
    }
}

fn scored_move(board: &Chess, root: &wire::Root) -> Option<Move> {
    let movement = chess::parse_move(board, &root.first_move).ok()?;
    (chess::uci(movement) == root.first_move
        && !matches!(root.score, wire::Score::Mate { moves: 0, .. }))
    .then_some(movement)
}

#[cfg(test)]
mod tests;
