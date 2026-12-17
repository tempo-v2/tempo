//! Forward optional one-position analysis to the local Stockfish companion.
use crate::{ApiError, ViewResult, chess, tactic_worker_protocol as wire};
use anyhow::{Result, ensure};
use axum::{Json, response::IntoResponse};
use pgn_reader::shakmaty::{Chess, Color, Position};
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::UnixStream,
    sync::Semaphore,
    time::{Instant, timeout_at},
};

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

#[derive(Clone)]
pub struct Endpoint {
    path: PathBuf,
    owner: u32,
    admission: Arc<Semaphore>,
}

impl Endpoint {
    pub fn new(database: &Path, owner: u32) -> Self {
        Self::at(wire::engine_path(database), owner)
    }

    fn at(path: PathBuf, owner: u32) -> Self {
        Self {
            path,
            owner,
            admission: Arc::new(Semaphore::new(1)),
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

#[derive(Clone)]
pub struct VerificationEndpoint(Endpoint);

impl VerificationEndpoint {
    pub fn new(database: &Path, owner: u32) -> Self {
        Self(Endpoint::at(wire::verification_path(database), owner))
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowseRequest {
    fen: String,
    #[serde(default)]
    scored: bool,
    #[serde(default)]
    move_analysis: bool,
}

pub async fn browse(
    opening_engine: Option<crate::opening_engine::Endpoint>,
    request: BrowseRequest,
    received_at: Instant,
) -> ViewResult {
    let board = chess::strict_position(&request.fen)
        .map_err(|_| ApiError(anyhow::anyhow!("InvalidRequest")))?;
    if request.move_analysis && request.scored {
        return Err(ApiError(anyhow::anyhow!("InvalidRequest")));
    }
    if request.move_analysis {
        return Ok(progressive_browse(opening_engine, request.fen, board,
            received_at + Duration::from_secs(wire::MOVE_ANALYSIS_SECONDS)).await);
    }
    let (mode, expected_depth, seconds) = if request.scored {
        (wire::EngineMode::LineReviewRoots, Some(wire::LINE_REVIEW_DEPTH), 5)
    } else {
        (wire::EngineMode::TopFive, None, 5)
    };
    let reply = evaluate_before(
        opening_engine.as_ref(),
        wire::EngineRequest { fen: request.fen, mode },
        received_at + Duration::from_secs(seconds),
    ).await;
    let reply = match reply {
        wire::EngineReply::Evaluated {
            engine,
            depth,
            lines,
        } if expected_depth == Some(depth) => {
            match rank_roots(&board, lines) {
                Ok(lines) => wire::EngineReply::Evaluated {
                    engine,
                    depth,
                    lines,
                },
                Err(_) => wire::EngineReply::Unavailable,
            }
        }
        wire::EngineReply::Evaluated { .. } | wire::EngineReply::Ranked { .. }
            if expected_depth.is_some() =>
        {
            wire::EngineReply::Unavailable
        }
        reply => reply,
    };
    Ok(Json(reply).into_response())
}

pub(crate) const PROGRESSIVE_MEDIA_TYPE: &str = "application/x-ndjson";

fn progressive_response(body: axum::body::Body) -> axum::response::Response {
    ([(axum::http::header::CONTENT_TYPE, PROGRESSIVE_MEDIA_TYPE)], body).into_response()
}

fn progressive_frame(reply: &wire::EngineReply) -> axum::body::Bytes {
    let mut encoded = wire::encode_frame(reply)
        .unwrap_or_else(|_| b"{\"status\":\"unavailable\"}".to_vec());
    encoded.push(b'\n');
    encoded.into()
}

pub(crate) fn progressive_single(reply: wire::EngineReply) -> axum::response::Response {
    progressive_response(axum::body::Body::from(progressive_frame(&reply)))
}

// The bounded producer owns the socket and admission permit. Dropping the
// response body closes its receiver and cancels the companion search.
async fn progressive_browse(endpoint: Option<Endpoint>, fen: String, board: Chess, deadline: Instant)
    -> axum::response::Response
{
    use wire::EngineReply;
    let Some(endpoint) = endpoint else { return progressive_single(EngineReply::Unavailable); };
    let Ok(permit) = endpoint.admission.clone().try_acquire_owned() else {
        return progressive_single(EngineReply::Busy);
    };
    let connected = timeout_at(deadline, async {
        let mut stream = endpoint.connect().await?;
        let mut message = serde_json::to_vec(&wire::EngineRequest { fen, mode: wire::EngineMode::MoveAnalysisRoots })?;
        message.push(b'\n');
        if message.len() > wire::ENGINE_REQUEST_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Oversized request"));
        }
        let sent = stream.write_all(&message).await.is_ok();
        Ok::<_, io::Error>((stream, sent))
    }).await;
    let Ok(Ok((stream, sent))) = connected else { return progressive_single(EngineReply::Unavailable); };
    let receiver = progressive_frames(stream, sent, permit, board, deadline);
    let frames = futures_util::stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|bytes| (Ok::<_, std::convert::Infallible>(bytes), receiver))
    });
    progressive_response(axum::body::Body::from_stream(frames))
}

fn progressive_frames(
    stream: impl AsyncRead + Unpin + Send + 'static,
    sent: bool,
    permit: tokio::sync::OwnedSemaphorePermit,
    board: Chess,
    deadline: Instant,
) -> tokio::sync::mpsc::Receiver<axum::body::Bytes> {
    use wire::EngineReply;
    // At most seven frames fit in this channel. A slow browser cannot hold
    // admission after the deadline, even if Hyper stops polling the body.
    let (sender, receiver) = tokio::sync::mpsc::channel(7);
    tokio::spawn(async move {
        let _permit = permit;
        let mut reader = BufReader::new(stream);
        let mut last = 0;
        loop {
            let mut bytes = Vec::new();
            let read = tokio::select! {
                _ = sender.closed() => break,
                result = timeout_at(deadline, async {
                    (&mut reader).take((wire::LIMIT + 2) as u64).read_until(b'\n', &mut bytes).await
                }) => result,
            };
            let reply = if bytes == wire::ENGINE_BUSY_FRAME
                && (matches!(read, Ok(Ok(_))) || matches!(read, Ok(Err(ref error)) if error.kind() == io::ErrorKind::ConnectionReset))
            {
                EngineReply::Busy
            } else {
                let payload = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
                if sent && matches!(read, Ok(Ok(_))) && payload.len() <= wire::LIMIT {
                    serde_json::from_slice::<EngineReply>(payload).unwrap_or(EngineReply::Unavailable)
                } else {
                    EngineReply::Unavailable
                }
            };
            let (reply, done) = match reply {
                EngineReply::Evaluated { engine, depth, lines }
                    if (8..=wire::MOVE_ANALYSIS_DEPTH).contains(&depth) && depth % 2 == 0 && depth > last =>
                {
                    match rank_roots(&board, lines) {
                        Ok(lines) => {
                            last = depth;
                            (EngineReply::Evaluated { engine, depth, lines }, depth == wire::MOVE_ANALYSIS_DEPTH)
                        }
                        Err(_) => (EngineReply::Unavailable, true),
                    }
                }
                EngineReply::Busy | EngineReply::Terminal | EngineReply::Unavailable => (reply, true),
                _ => (EngineReply::Unavailable, true),
            };
            // No waiting on browser backpressure. The channel has capacity
            // for the entire bounded delivery, including a final error.
            if sender.try_send(progressive_frame(&reply)).is_err() || done { break; }
        }
    });
    receiver
}

pub async fn evaluate(
    endpoint: Option<&Endpoint>,
    request: wire::EngineRequest,
) -> wire::EngineReply {
    evaluate_before(endpoint, request, Instant::now() + Duration::from_secs(5)).await
}

async fn evaluate_before(
    endpoint: Option<&Endpoint>,
    request: wire::EngineRequest,
    deadline: Instant,
) -> wire::EngineReply {
    forward(endpoint, request, deadline)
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
    endpoint: Option<&VerificationEndpoint>,
    fen: String,
    deadline: Instant,
) -> wire::QuickRootsReply {
    quick_roots_on(endpoint.map(|verification| &verification.0), fen, deadline).await
}

pub async fn audit_roots(
    endpoint: Option<&Endpoint>,
    fen: String,
    deadline: Instant,
) -> wire::QuickRootsReply {
    quick_roots_on(endpoint, fen, deadline).await
}

async fn quick_roots_on(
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
    endpoint: Option<&VerificationEndpoint>,
    [fen, second_fen]: [String; 2],
    deadline: Instant,
) -> Result<[wire::QuickRootsReply; 2], wire::QuickRootsReply> {
    let reply = forward(
        endpoint.map(|verification| &verification.0),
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

pub async fn threat_pair(
    endpoint: Option<&Endpoint>,
    [fen, second_fen]: [String; 2],
    deadline: Instant,
) -> wire::ThreatPairReply {
    forward(
        endpoint,
        wire::EngineRequest {
            fen,
            mode: wire::EngineMode::ThreatPair { second_fen, remaining_ms: 0 },
        },
        deadline,
    )
    .await
    .unwrap_or_else(|failure| match failure {
        wire::QuickRootsReply::Busy {} => wire::ThreatPairReply::Busy,
        _ => wire::ThreatPairReply::Unavailable,
    })
}

async fn forward<T: serde::de::DeserializeOwned>(
    endpoint: Option<&Endpoint>,
    mut request: wire::EngineRequest,
    deadline: Instant,
) -> Result<T, wire::QuickRootsReply> {
    use wire::QuickRootsReply::{Busy, Invalid, TimedOut, Unavailable};

    let endpoint = endpoint.ok_or(Unavailable {})?;
    let _permit = endpoint.admission.try_acquire().map_err(|_| Busy {})?;
    timeout_at(deadline, async {
        let mut stream = endpoint.connect().await.map_err(|_| Unavailable {})?;
        let budget = match &mut request.mode {
            wire::EngineMode::QuickRoots { remaining_ms }
            | wire::EngineMode::QuickRootPair { remaining_ms, .. } => {
                Some((remaining_ms, wire::QUICK_MAX_MILLIS))
            }
            wire::EngineMode::ThreatPair { remaining_ms, .. } => {
                Some((remaining_ms, wire::THREAT_MAX_MILLIS))
            }
            _ => None,
        };
        if let Some((remaining_ms, limit)) = budget {
            *remaining_ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(u128::from(limit)) as u16;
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
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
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
    async fn progressive_companion_reply_payload_limit() -> Result<()> {
        for (payload_len, delimiter, accepted) in [
            (wire::LIMIT, false, true),
            (wire::LIMIT, true, true),
            (wire::LIMIT + 1, false, false),
            (wire::LIMIT + 1, true, false),
        ] {
            let mut frame = serde_json::to_vec(&wire::EngineReply::Terminal)?;
            frame.resize(payload_len, b' ');
            if delimiter {
                frame.push(b'\n');
            }
            let (stream, mut companion) = tokio::io::duplex(frame.len());
            companion.write_all(&frame).await?;
            companion.shutdown().await?;
            let permit = Arc::new(Semaphore::new(1)).try_acquire_owned()?;
            let mut receiver = progressive_frames(
                stream,
                true,
                permit,
                Chess::default(),
                Instant::now() + Duration::from_secs(1),
            );
            let delivered = receiver.recv().await.expect("one final reply");
            let reply: wire::EngineReply = serde_json::from_slice(&delivered)?;
            assert!(
                matches!(
                    (reply, accepted),
                    (wire::EngineReply::Terminal, true) | (wire::EngineReply::Unavailable, false)
                ),
                "unexpected reply for payload length {payload_len} and delimiter {delimiter}"
            );
            assert!(receiver.recv().await.is_none());
        }
        Ok(())
    }

    #[tokio::test]
    async fn unpolled_progressive_body_releases_admission_at_deadline() -> Result<()> {
        let admission = Arc::new(Semaphore::new(1));
        let permit = admission.clone().try_acquire_owned()?;
        let (stream, mut peer) = tokio::io::duplex(1024);
        let receiver = progressive_frames(stream, true, permit, Chess::default(),
            Instant::now() + Duration::from_millis(30));
        // Never consume the HTTP-side queue; the companion has not produced any result.
        assert_eq!(admission.available_permits(), 0);
        let _permit = tokio::time::timeout(Duration::from_secs(1), admission.clone().acquire_owned()).await??;
        assert_eq!(peer.read_u8().await.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(receiver.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn contradictory_status_rejects_a_valid_root_pair() -> Result<()> {
        let evaluated = wire::QuickRootsReply::Evaluated {
            engine: "fixture".into(),
            depth: 8,
            lines: vec![wire::Root {
                first_move: "e2e4".into(),
                score: wire::Score::Centipawns { white: 0 },
            }],
        };
        let evaluated = serde_json::to_value(evaluated)?;
        let valid = serde_json::json!({"frames": [&evaluated, &evaluated]});
        let mut contradictory = valid.clone();
        contradictory["status"] = serde_json::json!("busy");
        for (reply, malformed) in [(valid, false), (contradictory, true)] {
            let (mut client, mut companion) = tokio::io::duplex(1024);
            wire::send(&mut companion, &reply).await?;
            let result = exchange::<wire::QuickRootPairReply>(&mut client, b"request\n").await;
            if malformed {
                assert!(matches!(result, Err(wire::QuickRootsReply::Malformed {})));
            } else {
                assert!(matches!(
                    result,
                    Ok(wire::QuickRootPairReply::Compared { .. })
                ));
            }
        }
        Ok(())
    }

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
