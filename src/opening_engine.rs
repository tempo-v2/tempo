//! Forward optional one-position analysis to the local Stockfish companion.
use crate::http_result::{ApiError, ViewResult};
use crate::{chess, tactic_worker_protocol as wire};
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
    sync::{Semaphore, SemaphorePermit, watch},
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
    explicit: watch::Sender<bool>,
    preempt: watch::Sender<()>,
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
            explicit: watch::Sender::new(false),
            preempt: watch::Sender::new(()),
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

/// A different socket and physical search slot. No live-board or Spar
/// operation can acquire this endpoint or signal its cancellation.
#[derive(Clone)]
pub(crate) struct ReviewEndpoint(Endpoint);

impl ReviewEndpoint {
    pub(crate) fn new(database: &Path, owner: u32) -> Self {
        Self(Endpoint::at(wire::review_path(database), owner))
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

#[cfg(test)]
thread_local! {
    pub(super) static DISPATCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub async fn browse(
    opening_engine: Option<crate::opening_engine::Endpoint>,
    request: BrowseRequest,
    received_at: Instant,
) -> ViewResult {
    #[cfg(test)]
    DISPATCHES.set(DISPATCHES.get() + 1);
    let deadline = received_at + Duration::from_secs(if request.move_analysis {
        wire::MOVE_ANALYSIS_SECONDS
    } else {
        5
    });
    let board = chess::strict_position(&request.fen);
    if Instant::now() >= deadline {
        return Ok(if request.move_analysis {
            progressive_single(wire::EngineReply::Unavailable)
        } else {
            Json(wire::EngineReply::Unavailable).into_response()
        });
    }
    let board = board.map_err(|_| ApiError(anyhow::anyhow!("InvalidRequest")))?;
    if request.move_analysis && request.scored {
        return Err(ApiError(anyhow::anyhow!("InvalidRequest")));
    }
    if request.move_analysis {
        return Ok(progressive_browse(opening_engine, request.fen, board, deadline).await);
    }
    let (mode, expected_depth) = if request.scored {
        (wire::EngineMode::LineReviewRoots, Some(wire::LINE_REVIEW_DEPTH))
    } else {
        (wire::EngineMode::TopFive, None)
    };
    let reply = evaluate_before(
        opening_engine.as_ref(),
        wire::EngineRequest { fen: request.fen, mode },
        deadline,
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
    let response = Json(reply).into_response();
    Ok(if Instant::now() >= deadline {
        Json(wire::EngineReply::Unavailable).into_response()
    } else {
        response
    })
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

// The producer owns the socket. A stopped browser cannot leave a search running.
fn progressive_permit(endpoint: &Endpoint, deadline: Instant)
    -> Option<tokio::sync::OwnedSemaphorePermit>
{
    if *endpoint.explicit.borrow() || Instant::now() >= deadline { return None; }
    endpoint.admission.clone().try_acquire_owned().ok()
}

async fn progressive_browse(endpoint: Option<Endpoint>, fen: String, board: Chess, deadline: Instant)
    -> axum::response::Response
{
    use wire::EngineReply;
    let Some(endpoint) = endpoint else { return progressive_single(EngineReply::Unavailable); };
    let mut preempt = endpoint.preempt.subscribe();
    let permit = progressive_permit(&endpoint, deadline);
    if Instant::now() >= deadline { return progressive_single(EngineReply::Unavailable); }
    let Some(permit) = permit else {
        return progressive_single(EngineReply::Busy);
    };
    {
        let reservation = endpoint.explicit.borrow();
        if Instant::now() >= deadline { return progressive_single(EngineReply::Unavailable); }
        if *reservation { return progressive_single(EngineReply::Busy); }
        preempt.borrow_and_update();
    }

    let (sender, receiver) = tokio::sync::mpsc::channel(7);
    tokio::spawn(async move {
        let mut last = 0;
        let mut permit = permit;
        for restarted in [false, true] {
            let resume = progressive_attempt(endpoint.connect(), &fen, &board, deadline,
                &mut preempt, &sender, &mut last).await;
            drop(permit);
            if !resume { return; }
            if restarted {
                let _ = sender.try_send(progressive_frame(&EngineReply::Unavailable));
                return;
            }
            // Stay within the original delivery and resume once. While the
            // explicit reservation is held, no new progressive delivery starts.
            let next = tokio::select! {
                _ = sender.closed() => return,
                next = timeout_at(deadline, resume_progressive(&endpoint, &mut preempt)) => next,
            };
            match next {
                _ if Instant::now() >= deadline => {
                    let _ = sender.try_send(progressive_frame(&EngineReply::Unavailable));
                    return;
                }
                Ok(Some(next)) => permit = next,
                Ok(None) => {
                    let _ = sender.try_send(progressive_frame(&EngineReply::Busy));
                    return;
                }
                Err(_) => {
                    let _ = sender.try_send(progressive_frame(&EngineReply::Unavailable));
                    return;
                }
            }
        }
    });
    let frames = futures_util::stream::unfold(receiver, move |mut receiver| async move {
        let mut bytes = receiver.recv().await?;
        if Instant::now() >= deadline {
            bytes = progressive_frame(&EngineReply::Unavailable);
            receiver.close();
            while receiver.try_recv().is_ok() {}
        }
        Some((Ok::<_, std::convert::Infallible>(bytes), receiver))
    });
    progressive_response(axum::body::Body::from_stream(frames))
}

async fn resume_progressive(endpoint: &Endpoint, preempt: &mut watch::Receiver<()>)
    -> Option<tokio::sync::OwnedSemaphorePermit>
{
    let mut explicit = endpoint.explicit.subscribe();
    loop {
        explicit.wait_for(|reserved| !*reserved).await.ok()?;
        let reservation = endpoint.explicit.borrow();
        if !*reservation {
            let permit = endpoint.admission.clone().try_acquire_owned().ok()?;
            preempt.borrow_and_update();
            return Some(permit);
        }
    }
}

async fn progressive_attempt<S: AsyncRead + AsyncWrite + Unpin>(
    connect: impl std::future::Future<Output = io::Result<S>>,
    fen: &str,
    board: &Chess,
    deadline: Instant,
    preempt: &mut watch::Receiver<()>,
    sender: &tokio::sync::mpsc::Sender<axum::body::Bytes>,
    last: &mut u8,
) -> bool {
    use wire::EngineReply;
    if Instant::now() >= deadline {
        let _ = sender.try_send(progressive_frame(&EngineReply::Unavailable));
        return false;
    }
    let connected = tokio::select! {
        biased;
        _ = sender.closed() => return false,
        Ok(()) = preempt.changed() => return true,
        result = timeout_at(deadline, connect) => result,
    };
    let Ok(Ok(mut stream)) = connected else {
        let _ = sender.try_send(progressive_frame(&EngineReply::Unavailable));
        return false;
    };
    let Ok(mut request) = serde_json::to_vec(&wire::EngineRequest {
        fen: fen.to_owned(), mode: wire::EngineMode::MoveAnalysisRoots,
    }) else {
        let _ = sender.try_send(progressive_frame(&EngineReply::Unavailable));
        return false;
    };
    request.push(b'\n');
    if request.len() > wire::ENGINE_REQUEST_BYTES {
        let _ = sender.try_send(progressive_frame(&EngineReply::Unavailable));
        return false;
    }

    let sent = tokio::select! {
        biased;
        _ = sender.closed() => {
            stop_progressive(BufReader::new(stream), deadline).await;
            return false;
        }
        Ok(()) = preempt.changed() => {
            // A partial write can already be visible to the companion.
            // Keep admission until it acknowledges the half-close.
            return stop_progressive(BufReader::new(stream), deadline).await;
        }
        result = timeout_at(deadline, write_before(&mut stream, &request, deadline)) => matches!(result, Ok(Ok(()))),
    };
    deliver_progressive(stream, sent, board, deadline, preempt, sender, last).await
}

async fn deliver_progressive(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    sent: bool,
    board: &Chess,
    deadline: Instant,
    preempt: &mut watch::Receiver<()>,
    sender: &tokio::sync::mpsc::Sender<axum::body::Bytes>,
    last: &mut u8,
) -> bool {
    use wire::EngineReply;
    let mut reader = BufReader::new(stream);
    let mut seen = 0;
    let resume = loop {
        let mut bytes = Vec::new();
        let read = tokio::select! {
            biased;
            _ = sender.closed() => break false,
            Ok(()) = preempt.changed() => break true,
            result = timeout_at(deadline, async {
                (&mut reader).take((wire::LIMIT + 2) as u64).read_until(b'\n', &mut bytes).await
            }) => result,
        };
        if Instant::now() >= deadline {
            let _ = sender.try_send(progressive_frame(&EngineReply::Unavailable));
            break false;
        }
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
                if (8..=wire::MOVE_ANALYSIS_DEPTH).contains(&depth) && depth % 2 == 0 && depth > seen =>
            {
                seen = depth;
                match rank_roots(board, lines) {
                    Ok(lines) => {
                        if depth <= *last { continue; }
                        *last = depth;
                        (EngineReply::Evaluated { engine, depth, lines }, depth == wire::MOVE_ANALYSIS_DEPTH)
                    }
                    Err(_) => (EngineReply::Unavailable, true),
                }
            }
            EngineReply::Busy | EngineReply::Terminal | EngineReply::Unavailable => (reply, true),
            _ => (EngineReply::Unavailable, true),
        };
        let frame = progressive_frame(&reply);
        if Instant::now() >= deadline {
            let _ = sender.try_send(progressive_frame(&EngineReply::Unavailable));
            break false;
        }
        if sender.try_send(frame).is_err() || done { break false; }
    };
    let cleaned = stop_progressive(reader, deadline).await;
    resume && cleaned
}

async fn stop_progressive(
    mut reader: BufReader<impl AsyncRead + AsyncWrite + Unpin>,
    deadline: Instant,
) -> bool {
    // Half-close the request to cancel, and hold admission until the companion
    // closes its reply side after physical cleanup. Drain a bounded reply.
    let cleaned = timeout_at(deadline, async {
        reader.get_mut().shutdown().await?;
        let limit = 7 * (wire::LIMIT + 1) as u64;
        tokio::io::copy(&mut reader.take(limit + 1), &mut tokio::io::sink()).await.map(|bytes| bytes <= limit)
    }).await;
    matches!(cleaned, Ok(Ok(true)))
}

pub(crate) struct ExplicitTurn<'a> {
    endpoint: &'a Endpoint,
    _admission: SemaphorePermit<'a>,
    _reservation: ExplicitReservation<'a>,
}

struct ExplicitReservation<'a>(&'a watch::Sender<bool>);

impl Drop for ExplicitReservation<'_> {
    fn drop(&mut self) {
        self.0.send_replace(false);
    }
}

pub(crate) async fn reserve_explicit(endpoint: Option<&Endpoint>, deadline: Instant)
    -> Result<ExplicitTurn<'_>, wire::QuickRootsReply>
{
    use wire::QuickRootsReply::{Busy, TimedOut, Unavailable};
    let endpoint = endpoint.ok_or(Unavailable {})?;
    if Instant::now() >= deadline { return Err(TimedOut {}); }
    let reserved = endpoint.explicit.send_if_modified(|reserved| {
        // Waiting for a reader of the reservation may consume the budget.
        if *reserved || Instant::now() >= deadline { return false; }
        *reserved = true;
        endpoint.preempt.send_replace(());
        true
    });
    if !reserved {
        return Err(if Instant::now() >= deadline { TimedOut {} } else { Busy {} });
    }
    let reservation = ExplicitReservation(&endpoint.explicit);
    let admission = timeout_at(deadline, endpoint.admission.acquire()).await
        .map_err(|_| TimedOut {})?.map_err(|_| Unavailable {})?;
    if Instant::now() >= deadline { return Err(TimedOut {}); }
    Ok(ExplicitTurn { endpoint, _admission: admission, _reservation: reservation })
}

async fn evaluate_before(
    endpoint: Option<&Endpoint>,
    request: wire::EngineRequest,
    deadline: Instant,
) -> wire::EngineReply {
    forward_explicit(endpoint, request, deadline).await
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
    forward_explicit(
        endpoint,
        wire::EngineRequest {
            fen,
            mode: wire::EngineMode::CompareReplies { moves, remaining_ms: 0 },
        },
        deadline.min(Instant::now() + Duration::from_millis(u64::from(wire::REPLY_COMPARISON_MAX_MILLIS))),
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

pub(crate) async fn spar_roots(
    endpoint: Option<&Endpoint>, fen:String, history:wire::PositionHistory,
    root:Option<String>, deadline:Instant,
) -> wire::SparRootsReply {
    let max = if root.is_some() {5000} else {wire::QUICK_MAX_MILLIS};
    background_roots(endpoint, fen, deadline, max, wire::ENGINE_REQUEST_BYTES,
        |remaining_ms| wire::EngineMode::SparRoots {history,root,remaining_ms}).await
}

pub(crate) async fn history_roots(
    endpoint: Option<&ReviewEndpoint>, fen:String, history:wire::PositionHistory,
    depth:u8, deadline:Instant,
) -> wire::SparRootsReply {
    let max = if depth == 12 {wire::PREVIEW_MILLIS} else {wire::CONFIRM_MILLIS};
    background_roots(endpoint.map(|review| &review.0), fen, deadline, max, wire::HISTORY_REQUEST_BYTES,
        |remaining_ms| wire::EngineMode::HistoryRoots {history,depth,remaining_ms}).await
}

/// The single Impact slot accepts depth 16 and 18 exchange verification
/// alongside depth 12 report comparisons. Both use the remaining turn budget.
pub(crate) async fn exchange_roots(
    database: &Path, owner: u32, fen: String, history: wire::PositionHistory, depth:u8, deadline: Instant,
) -> wire::SparRootsReply {
    let endpoint = Endpoint::at(wire::impact_path(database), owner);
    background_roots(Some(&endpoint), fen, deadline, wire::CONFIRM_MILLIS, wire::HISTORY_REQUEST_BYTES,
        |remaining_ms| wire::EngineMode::HistoryRoots { history, depth, remaining_ms }).await
}

pub(crate) async fn impact_roots(
    database: &Path, owner: u32, fen: String, history: wire::PositionHistory, deadline: Instant,
) -> wire::SparRootsReply {
    let endpoint = Endpoint::at(wire::impact_path(database), owner);
    background_roots(Some(&endpoint), fen, deadline, wire::PREVIEW_MILLIS, wire::HISTORY_REQUEST_BYTES,
        |remaining_ms| wire::EngineMode::HistoryRoots { history, depth: 12, remaining_ms }).await
}

async fn background_roots(
    endpoint: Option<&Endpoint>, fen:String, deadline:Instant, max:u16, limit:usize,
    mode:impl FnOnce(u16) -> wire::EngineMode,
) -> wire::SparRootsReply {
    use wire::SparRootsReply as Reply;
    let Some(endpoint)=endpoint else {return Reply::Unavailable {}};
    if Instant::now() >= deadline {return Reply::TimedOut {};}
    let mut preempt=endpoint.preempt.subscribe();
    let _permit = {
        let reservation=endpoint.explicit.borrow();
        if *reservation {return Reply::Busy {};}
        let Ok(permit)=endpoint.admission.try_acquire() else {return Reply::Busy {}};
        permit
    };
    let connected=tokio::select! {
        biased;
        _=preempt.changed()=>return Reply::Busy {},
        result=timeout_at(deadline,endpoint.connect())=>result,
    };
    let mut stream = match connected {
        Ok(Ok(stream)) => stream,
        Ok(Err(_)) => return Reply::Unavailable {},
        Err(_) => return Reply::TimedOut {},
    };
    let remaining_ms=deadline.saturating_duration_since(Instant::now()).as_millis()
        .min(u128::from(max)) as u16;
    let Ok(mut request)=serde_json::to_vec(&wire::EngineRequest {
        fen, mode:mode(remaining_ms),
    }) else {return Reply::Invalid {}};
    request.push(b'\n');
    if remaining_ms == 0 || Instant::now() >= deadline {return Reply::TimedOut {};}
    if request.len()>limit {return Reply::Invalid {};}
    let reply=tokio::select! {
        biased;
        _=preempt.changed()=>Err(wire::QuickRootsReply::Busy {}),
        result=timeout_at(deadline,exchange(&mut stream,&request,deadline))=>result.unwrap_or(Err(wire::QuickRootsReply::TimedOut {})),
    };
    // Wait for acknowledgment up to the request deadline. The companion owns
    // the physical permit independently through cleanup after a client timeout.
    if reply.is_err() { stop_progressive(BufReader::new(stream),deadline).await; }
    // A complete IPC frame can win timeout_at's first poll after expiry.
    // Neither Spar nor Paste Review may use that late evaluation.
    if Instant::now() >= deadline { return Reply::TimedOut {}; }
    reply.unwrap_or_else(|failure|match failure {
        wire::QuickRootsReply::Busy{}=>Reply::Busy{},
        wire::QuickRootsReply::TimedOut{}=>Reply::TimedOut{},
        wire::QuickRootsReply::Malformed{}=>Reply::Malformed{},
        wire::QuickRootsReply::Invalid{}=>Reply::Invalid{},
        _=>Reply::Unavailable{},
    })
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

pub(crate) async fn threat_pair(
    turn: &ExplicitTurn<'_>,
    [fen, second_fen]: [String; 2],
    deadline: Instant,
) -> wire::ThreatPairReply {
    forward_admitted(
        turn.endpoint,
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

pub(crate) async fn lesson_lines(database: &Path, fen: String) -> Option<Vec<Vec<String>>> {
    let owner = wire::private_directory_owner(database).ok()?;
    let endpoint = Endpoint::at(wire::impact_path(database), owner);
    let request = wire::EngineRequest { fen, mode: wire::EngineMode::LessonLines { remaining_ms: 0 } };
    forward(Some(&endpoint), request, Instant::now() + Duration::from_secs(5)).await.ok()
}

async fn forward_explicit<T: serde::de::DeserializeOwned>(
    endpoint: Option<&Endpoint>,
    request: wire::EngineRequest,
    deadline: Instant,
) -> Result<T, wire::QuickRootsReply> {
    let turn = reserve_explicit(endpoint, deadline).await?;
    forward_admitted(turn.endpoint, request, deadline).await
}

async fn forward<T: serde::de::DeserializeOwned>(
    endpoint: Option<&Endpoint>,
    request: wire::EngineRequest,
    deadline: Instant,
) -> Result<T, wire::QuickRootsReply> {
    use wire::QuickRootsReply::{Busy, Unavailable};

    let endpoint = endpoint.ok_or(Unavailable {})?;
    let _permit = {
        let reservation = endpoint.explicit.borrow();
        if *reservation { return Err(Busy {}); }
        endpoint.admission.try_acquire().map_err(|_| Busy {})?
    };
    forward_admitted(endpoint, request, deadline).await
}

async fn forward_admitted<T: serde::de::DeserializeOwned>(
    endpoint: &Endpoint,
    mut request: wire::EngineRequest,
    deadline: Instant,
) -> Result<T, wire::QuickRootsReply> {
    use wire::QuickRootsReply::{Invalid, TimedOut, Unavailable};
    if Instant::now() >= deadline { return Err(TimedOut {}); }
    let result = timeout_at(deadline, async {
        let mut stream = endpoint.connect().await.map_err(|_| Unavailable {})?;
        let budget = match &mut request.mode {
            wire::EngineMode::QuickRoots { remaining_ms }
            | wire::EngineMode::QuickRootPair { remaining_ms, .. } => {
                Some((remaining_ms, wire::QUICK_MAX_MILLIS))
            }
            wire::EngineMode::LessonLines { remaining_ms } |
            wire::EngineMode::CompareReplies { remaining_ms, .. } => {
                Some((remaining_ms, wire::REPLY_COMPARISON_MAX_MILLIS))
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
        exchange(&mut stream, &message, deadline).await
    })
    .await;
    if Instant::now() >= deadline { return Err(TimedOut {}); }
    result.map_err(|_| TimedOut {})?
}

// A stalled socket may become writable after the caller's timer elapsed.
// Do not start or resume a partial request on that poll.
async fn write_before(
    stream: &mut (impl AsyncWrite + Unpin),
    request: &[u8],
    deadline: Instant,
) -> io::Result<()> {
    let write = stream.write_all(request);
    tokio::pin!(write);
    std::future::poll_fn(|cx| {
        if Instant::now() >= deadline {
            return std::task::Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
        }
        write.as_mut().poll(cx)
    }).await
}

async fn exchange<T: serde::de::DeserializeOwned>(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    request: &[u8],
    deadline: Instant,
) -> Result<T, wire::QuickRootsReply> {
    use wire::QuickRootsReply::{Busy, Malformed, Unavailable};

    let sent = write_before(stream, request, deadline).await;
    if Instant::now() >= deadline { return Err(wire::QuickRootsReply::TimedOut {}); }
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

    fn progressive_frames(
        stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        sent: bool,
        permit: tokio::sync::OwnedSemaphorePermit,
        board: Chess,
        deadline: Instant,
    ) -> tokio::sync::mpsc::Receiver<axum::body::Bytes> {
        let (sender, receiver) = tokio::sync::mpsc::channel(7);
        tokio::spawn(async move {
            let _permit = permit;
            let (_preempt, mut receiver) = watch::channel(());
            deliver_progressive(stream, sent, &board, deadline, &mut receiver, &sender, &mut 0).await;
        });
        receiver
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn automatic_admission_cannot_claim_the_explicit_reservation() -> Result<()> {
        let endpoint = Endpoint::at("/unused".into(), 0);
        let deadline = Instant::now() + Duration::from_secs(2);
        let automatic_critical_section = endpoint.explicit.borrow();
        assert!(!*automatic_critical_section);
        let automatic = endpoint.admission.try_acquire()?;
        let mut preempt = endpoint.preempt.subscribe();
        let (started, attempting) = std::sync::mpsc::channel();
        let contender = endpoint.clone();
        let request = tokio::spawn(async move {
            started.send(()).unwrap();
            reserve_explicit(Some(&contender), deadline).await.is_ok()
        });
        // The automatic request can protect its atomic handoff without taking
        // the visible reservation or rejecting the explicit request.
        attempting.recv_timeout(Duration::from_secs(1))?;
        assert!(!request.is_finished());
        drop(automatic_critical_section);
        tokio::time::timeout(Duration::from_secs(1), preempt.changed()).await??;
        assert!(*endpoint.explicit.borrow());
        assert!(!request.is_finished());
        drop(automatic);
        assert!(request.await?);
        assert!(!*endpoint.explicit.borrow());
        Ok(())
    }

    async fn buffered_background_results() -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        use wire::SparRootsReply as Reply;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("engine");
        let peer = tokio::net::UnixListener::bind(&path)?;
        let endpoint = Endpoint::at(path, dir.path().metadata()?.uid());
        let board = Chess::default();
        let fen = chess::fen(&board);
        let mut observed = Vec::new();
        for late in [false, true] {
            for paste in [false, true] {
                let deadline = Instant::now() + Duration::from_secs(1);
                let client = async {
                    let history = wire::PositionHistory { start:fen.clone(), moves:vec![] };
                    let response = if paste {
                        let review = ReviewEndpoint(endpoint.clone());
                        history_roots(Some(&review), fen.clone(), history, 12, deadline).await
                    } else {
                        spar_roots(Some(&endpoint), fen.clone(), history, None, deadline).await
                    };
                    Ok::<_, anyhow::Error>(match response {
                        Reply::Evaluated { .. } => true,
                        Reply::TimedOut {} => false,
                        _ => anyhow::bail!("unexpected history reply"),
                    })
                };
                tokio::pin!(client);
                let serve = async {
                    let (mut stream, _) = peer.accept().await?;
                    let request = wire::read_test_engine_request(&mut stream).await?;
                    assert_eq!(matches!(request.mode,wire::EngineMode::HistoryRoots { .. }), paste);
                    let lines = chess::legal(&board).into_iter().map(|first_move| wire::ReplyLine {
                        variation: vec![first_move.clone()], first_move,
                        score:wire::Score::Centipawns { white:10 },
                    }).collect();
                    wire::send(&mut stream, &Reply::Evaluated { engine:"test".into(), depth:12, lines }).await
                };
                tokio::select! {
                    biased;
                    result = timeout_at(deadline, serve) => result??,
                    result = &mut client => anyhow::bail!("client returned before reply: {result:?}"),
                }
                // Hold only client polling. The complete reply is already on its Unix socket.
                if late { tokio::time::sleep_until(deadline).await; }
                observed.push(client.await?);
            }
        }
        assert_eq!(observed, [true, true, false, false]);
        Ok(())
    }

    #[tokio::test]
    async fn move_analysis_and_paste_review_run_independently() -> Result<()> {
        buffered_background_results().await?;
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir()?;
        let database = dir.path().join("db");
        std::fs::create_dir(database.with_extension("tq"))?;
        let owner = dir.path().metadata()?.uid();
        let review_socket = tokio::net::UnixListener::bind(wire::review_path(&database))?;
        let live_socket = tokio::net::UnixListener::bind(wire::engine_path(&database))?;
        let endpoint = Endpoint::new(&database, owner);
        let review = ReviewEndpoint::new(&database, owner);
        let deadline = Instant::now() + Duration::from_secs(3);
        let board = Chess::default();
        let fen = chess::fen(&board);
        let scan = tokio::spawn(async move {
            crate::paste_engine::evaluate_stage(Some(&review), fen, vec![], "e2e4".into(), 20).await
        });
        let (mut history,_) = timeout_at(deadline, review_socket.accept()).await??;
        let request = wire::read_test_engine_request(&mut history).await?;
        ensure!(matches!(request.mode,wire::EngineMode::HistoryRoots {depth:20,..}));
        let response = progressive_browse(Some(endpoint.clone()), chess::fen(&board), board.clone(), deadline).await;
        let (mut live,_) = timeout_at(deadline, live_socket.accept()).await??;
        let request = wire::read_test_engine_request(&mut live).await?;
        ensure!(matches!(request.mode,wire::EngineMode::MoveAnalysisRoots));
        ensure!(!scan.is_finished());
        let lines = chess::legal(&board).into_iter().map(|first_move| wire::ReplyLine {
            variation: vec![first_move.clone()], first_move,
            score:wire::Score::Centipawns { white:10 },
        }).collect();
        wire::send(&mut history, &wire::SparRootsReply::Evaluated {
            engine:"test".into(), depth:20, lines,
        }).await?;
        assert_eq!(timeout_at(deadline, scan).await??.unwrap()["loss"], 0);
        assert_eq!(endpoint.admission.available_permits(), 0);
        wire::send(&mut live, &wire::EngineReply::Terminal).await?;
        let body = timeout_at(deadline, axum::body::to_bytes(response.into_body(), 1024)).await??;
        assert_eq!(body, progressive_frame(&wire::EngineReply::Terminal));
        Ok(())
    }

    #[tokio::test]
    async fn explicit_request_preempts_spar_roots_and_waits_for_peer_cleanup() -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("engine");
        let peer = tokio::net::UnixListener::bind(&path)?;
        let endpoint = Endpoint::at(path, dir.path().metadata()?.uid());
        assert!(matches!(spar_roots(Some(&endpoint), String::new(),
            wire::PositionHistory { start:String::new(), moves:vec![] }, None, Instant::now()).await,
            wire::SparRootsReply::TimedOut {}));
        let deadline = Instant::now() + Duration::from_secs(2);
        let client_endpoint = endpoint.clone();
        let background = tokio::spawn(async move {
            spar_roots(Some(&client_endpoint),String::new(),wire::PositionHistory {start:String::new(),moves:vec![]},None,deadline).await
        });
        let (mut stream,_) = peer.accept().await?;
        let request:wire::EngineRequest = wire::read_test_engine_request(&mut stream).await?;
        ensure!(matches!(request.mode,wire::EngineMode::SparRoots{..}));
        let explicit = reserve_explicit(Some(&endpoint),deadline);
        tokio::pin!(explicit);
        assert!(poll_pending(explicit.as_mut()).await);
        let mut byte = [0;1];
        assert_eq!(tokio::time::timeout_at(deadline, stream.read(&mut byte)).await??,0);
        assert!(poll_pending(explicit.as_mut()).await);
        drop(stream);
        assert!(explicit.await.is_ok());
        assert!(matches!(background.await?,wire::SparRootsReply::Busy{}));
        Ok(())
    }

    async fn poll_pending(mut future: std::pin::Pin<&mut impl std::future::Future>) -> bool {
        std::future::poll_fn(|cx| std::task::Poll::Ready(future.as_mut().poll(cx).is_pending())).await
    }

    #[tokio::test]
    async fn expired_requests_cannot_preempt_or_publish_ready_results() -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        use wire::EngineReply;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("engine");
        let listener = tokio::net::UnixListener::bind(&path)?;
        let endpoint = Endpoint::at(path, dir.path().metadata()?.uid());
        let preempt = endpoint.preempt.subscribe();
        let expired = Instant::now();
        let stale = reserve_explicit(Some(&endpoint), expired).await;
        let timed_out = matches!(stale, Err(wire::QuickRootsReply::TimedOut {}));
        drop(stale);
        let stale_preemption = preempt.has_changed()?;
        let active = endpoint.admission.try_acquire()?;
        assert!(progressive_permit(&endpoint, expired).is_none());
        drop(active);
        let (stream, mut peer) = tokio::io::duplex(1024);
        wire::send(&mut peer, &EngineReply::Terminal).await?;
        peer.shutdown().await?;
        let mut frames = progressive_frames(stream, true, endpoint.admission.clone().try_acquire_owned()?,
            Chess::default(), expired);
        let frame = frames.recv().await.unwrap();
        let mut replies = Vec::new();
        for late in [false, true] {
            let deadline = Instant::now() + Duration::from_secs(1);
            let mut request = Box::pin(evaluate_before(Some(&endpoint), wire::EngineRequest {
                fen: chess::fen(&Chess::default()), mode: wire::EngineMode::TopFive,
            }, deadline));
            let serve = async {
                let (mut peer, _) = listener.accept().await?;
                wire::read_test_engine_request(&mut peer).await?;
                wire::send(&mut peer, &EngineReply::Terminal).await
            };
            tokio::select! {
                biased;
                result = timeout_at(deadline, serve) => result??,
                _ = &mut request => anyhow::bail!("early engine reply"),
            }
            if late { tokio::time::sleep_until(deadline).await; }
            replies.push(matches!(request.await, EngineReply::Terminal));
        }
        // A partial write may resume when both the socket and timer are ready.
        let (mut writer, mut reader) = tokio::io::duplex(1);
        let deadline = Instant::now() + Duration::from_millis(100);
        let mut sending = Box::pin(write_before(&mut writer, b"ab", deadline));
        assert!(poll_pending(sending.as_mut()).await);
        assert_eq!(reader.read_u8().await?, b'a');
        tokio::time::sleep_until(deadline).await;
        assert_eq!(sending.await.unwrap_err().kind(), io::ErrorKind::TimedOut);
        drop(writer);
        assert_eq!(reader.read_u8().await.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);

        // Only the two timely explicit admissions should have preempted.
        assert!(preempt.has_changed()?);
        assert_eq!((timed_out, stale_preemption, frame, replies),
            (true, false, progressive_frame(&EngineReply::Unavailable), vec![true, false]));
        Ok(())
    }

    #[tokio::test]
    async fn explicit_priority_preempts_dispatched_and_undispatched_ipc() -> Result<()> {
        let request = chess::fen(&Chess::default());
        let board = Chess::default();
        let deadline = Instant::now() + Duration::from_secs(2);
        let (frames, _recipient) = tokio::sync::mpsc::channel(7);

        let (preempt, mut cancelled) = watch::channel(());
        let mut last = 0;
        let mut connecting = Box::pin(progressive_attempt(
            std::future::pending::<io::Result<UnixStream>>(),
            &request, &board, deadline, &mut cancelled, &frames, &mut last,
        ));
        assert!(poll_pending(connecting.as_mut()).await);
        preempt.send_replace(());
        assert!(tokio::time::timeout(Duration::from_millis(100), connecting).await?);

        let (preempt, mut cancelled) = watch::channel(());
        let (stream, mut peer) = tokio::io::duplex(1);
        let mut sending = Box::pin(progressive_attempt(
            std::future::ready(Ok(stream)),
            &request, &board, deadline, &mut cancelled, &frames, &mut last,
        ));
        assert!(poll_pending(sending.as_mut()).await);
        preempt.send_replace(());
        assert!(poll_pending(sending.as_mut()).await, "partial IPC must await cleanup");
        let mut partial = Vec::new();
        peer.read_to_end(&mut partial).await?;
        assert_eq!(partial, b"{");
        drop(peer);
        assert!(tokio::time::timeout(Duration::from_millis(100), sending).await?);
        Ok(())
    }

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
            let result = exchange::<wire::QuickRootPairReply>(&mut client, b"request\n", Instant::now() + Duration::from_secs(1)).await;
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
                match exchange::<wire::QuickRootPairReply>(&mut client, b"request\n", Instant::now() + Duration::from_secs(1)).await {
                    Ok(_) => panic!("A closed request stream returned a normal reply"),
                    Err(rejection) => rejection,
                };
            assert_eq!(serde_json::to_value(rejection).unwrap()["status"], status);
        }
    }
}
