//! Forward optional one-position analysis to the local Stockfish companion.
use crate::{ApiError, ViewResult, chess, tactic_worker_protocol as wire};
use anyhow::{Result, ensure};
use axum::{Json, response::IntoResponse};
use pgn_reader::shakmaty::{Chess, Color, Position};
use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    net::UnixStream,
    sync::Semaphore,
    time::{Instant, timeout_at},
};

// Scores on the private engine interface are relative to White. Consumers
// compare them from the side to move, keeping mate distance separate from CP.
impl wire::Score {
    pub(crate) fn order(self, side: wire::Side) -> (i8, i64) {
        match self {
            Self::Centipawns { white } => (
                0,
                i64::from(white) * if side == wire::Side::White { 1 } else { -1 },
            ),
            Self::Mate { winner, moves } if winner == side => (1, -i64::from(moves)),
            Self::Mate { moves, .. } => (-1, i64::from(moves)),
        }
    }
}

/// Require one valid score for every legal root before comparing evaluations.
pub fn rank_roots(board: &Chess, mut lines: Vec<wire::Root>) -> Result<Vec<wire::Root>> {
    let mut legal: std::collections::HashSet<_> = chess::legal(board).into_iter().collect();
    ensure!(
        !legal.is_empty()
            && lines.len() == legal.len()
            && lines.iter().all(|root| legal.remove(&root.first_move)
                && !matches!(root.score, wire::Score::Mate { moves: 0, .. })),
        "Incomplete position evaluation"
    );
    let side = if board.turn() == Color::White {
        wire::Side::White
    } else {
        wire::Side::Black
    };
    lines.sort_by(|a, b| {
        b.score
            .order(side)
            .cmp(&a.score.order(side))
            .then(a.first_move.cmp(&b.first_move))
    });
    Ok(lines)
}

static SLOT: Semaphore = Semaphore::const_new(1);

#[derive(Clone)]
pub struct Endpoint {
    path: PathBuf,
    owner: u32,
}

impl Endpoint {
    pub fn new(database: &Path, owner: u32) -> Self {
        Self {
            path: wire::engine_path(database),
            owner,
        }
    }

    async fn connect(&self) -> io::Result<UnixStream> {
        let stream = UnixStream::connect(&self.path).await?;
        if stream.peer_cred()?.uid() != self.owner {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Unexpected engine peer",
            ));
        }
        Ok(stream)
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowseRequest {
    fen: String,
    #[serde(default)]
    scored: bool,
}

pub async fn browse(
    opening_engine: Option<crate::opening_engine::Endpoint>,
    request: BrowseRequest,
) -> ViewResult {
    let board = chess::strict_position(&request.fen)
        .map_err(|_| ApiError(anyhow::anyhow!("InvalidRequest")))?;
    let reply = if request.scored && board.legal_moves().is_empty() {
        wire::EngineReply::Terminal
    } else if request.scored {
        let deadline = Instant::now() + Duration::from_millis(u64::from(wire::QUICK_MAX_MILLIS));
        match quick_roots(opening_engine.as_ref(), request.fen, deadline).await {
            wire::QuickRootsReply::Evaluated {
                engine,
                depth,
                lines,
            } => match rank_roots(&board, lines) {
                Ok(lines) => wire::EngineReply::Evaluated {
                    engine,
                    depth,
                    lines,
                },
                Err(_) => wire::EngineReply::Unavailable,
            },
            wire::QuickRootsReply::Busy {} => wire::EngineReply::Busy,
            _ => wire::EngineReply::Unavailable,
        }
    } else {
        evaluate(
            opening_engine.as_ref(),
            wire::EngineRequest {
                fen: request.fen,
                mode: wire::EngineMode::TopFive,
            },
        )
        .await
    };
    Ok(Json(reply).into_response())
}

pub async fn evaluate(
    endpoint: Option<&Endpoint>,
    request: wire::EngineRequest,
) -> wire::EngineReply {
    forward(endpoint, request, Instant::now() + Duration::from_secs(5))
        .await
        .unwrap_or_else(|failure| match failure {
            wire::QuickRootsReply::Busy {} => wire::EngineReply::Busy,
            _ => wire::EngineReply::Unavailable,
        })
}

/// Evaluate both authored replies with the best legal root as a baseline.
pub async fn compare_replies(
    endpoint: Option<&Endpoint>,
    fen: String,
    moves: [String; 2],
    deadline: Instant,
) -> wire::ReplyComparison {
    forward(
        endpoint,
        wire::EngineRequest {
            fen,
            mode: wire::EngineMode::CompareReplies { moves },
        },
        deadline.min(Instant::now() + Duration::from_secs(5)),
    )
    .await
    .unwrap_or_else(|failure| match failure {
        wire::QuickRootsReply::Busy {} => wire::ReplyComparison::Busy,
        _ => wire::ReplyComparison::Unavailable,
    })
}

/// Request scoped quick evidence using the caller's original operation deadline.
pub async fn quick_roots(
    endpoint: Option<&Endpoint>,
    fen: String,
    deadline: Instant,
) -> wire::QuickRootsReply {
    forward(
        endpoint,
        wire::EngineRequest {
            fen,
            mode: wire::EngineMode::QuickRoots { remaining_ms: 0 },
        },
        deadline,
    )
    .await
    .unwrap_or_else(|failure| failure)
}

pub async fn quick_root_pair(
    endpoint: Option<&Endpoint>,
    [fen, second_fen]: [String; 2],
    deadline: Instant,
) -> Result<[wire::QuickRootsReply; 2], wire::QuickRootsReply> {
    let reply = forward(
        endpoint,
        wire::EngineRequest {
            fen,
            mode: wire::EngineMode::QuickRootPair {
                second_fen,
                remaining_ms: 0,
            },
        },
        deadline,
    )
    .await?;
    match reply {
        wire::QuickRootPairReply::Compared { frames } => Ok(frames),
        wire::QuickRootPairReply::Failure(failure) => Err(failure),
    }
}

async fn forward<T: serde::de::DeserializeOwned>(
    endpoint: Option<&Endpoint>,
    mut request: wire::EngineRequest,
    deadline: Instant,
) -> Result<T, wire::QuickRootsReply> {
    use wire::QuickRootsReply::{Busy, Invalid, TimedOut, Unavailable};

    let endpoint = endpoint.ok_or(Unavailable {})?;
    let _permit = SLOT.try_acquire().map_err(|_| Busy {})?;
    timeout_at(deadline, async {
        let mut stream = endpoint.connect().await.map_err(|_| Unavailable {})?;
        if let wire::EngineMode::QuickRoots { remaining_ms }
        | wire::EngineMode::QuickRootPair { remaining_ms, .. } = &mut request.mode
        {
            *remaining_ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(u128::from(wire::QUICK_MAX_MILLIS)) as u16;
            if *remaining_ms == 0 {
                return Err(TimedOut {});
            }
        }
        let mut message = serde_json::to_vec(&request).map_err(|_| Invalid {})?;
        message.push(b'\n');
        if message.len() > wire::ENGINE_REQUEST_BYTES {
            return Err(Invalid {});
        }
        exchange(&mut stream, &message).await
    })
    .await
    .map_err(|_| TimedOut {})?
}

async fn exchange<T: serde::de::DeserializeOwned>(
    stream: &mut UnixStream,
    request: &[u8],
) -> Result<T, wire::QuickRootsReply> {
    use wire::QuickRootsReply::{Busy, Malformed, Unavailable};

    let sent = stream.write_all(request).await;
    let mut reply = Vec::new();
    let received = wire::read_frame(stream, &mut reply).await;
    // The companion can reject a connection before reading a request. Its
    // complete Busy reply can arrive even when this write sees a closed peer.
    if reply == wire::ENGINE_BUSY_FRAME
        && matches!(
            received.as_ref().map_err(|error| error.kind()),
            Ok(()) | Err(io::ErrorKind::ConnectionReset)
        )
    {
        return Err(Busy {});
    }
    sent.map_err(|_| Unavailable {})?;
    received
        .and_then(|()| Ok(serde_json::from_slice(&reply)?))
        .map_err(|error| match error.kind() {
            io::ErrorKind::InvalidData if error.get_ref().is_some() => Malformed {},
            _ => Unavailable {},
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_complete_busy_survives_a_closed_request_stream() {
        for (reply, status) in [
            (wire::ENGINE_BUSY_FRAME, "busy"),
            (br#"{"status":"busy""#.as_slice(), "unavailable"),
            (br#"{"status":"timed_out"}"#.as_slice(), "unavailable"),
            (b"".as_slice(), "unavailable"),
        ] {
            let (mut client, mut companion) = UnixStream::pair().unwrap();
            companion.write_all(reply).await.unwrap();
            drop(companion);
            let rejection =
                match exchange::<wire::QuickRootPairReply>(&mut client, b"request\n").await {
                    Ok(_) => panic!("A closed request stream returned a normal reply"),
                    Err(rejection) => rejection,
                };
            assert_eq!(serde_json::to_value(rejection).unwrap()["status"], status);
        }
    }
}
