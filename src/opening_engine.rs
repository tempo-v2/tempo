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
    interrupt_scan: watch::Sender<()>,
    scan_handoff: Arc<Semaphore>,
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
            interrupt_scan: watch::Sender::new(()),
            scan_handoff: Arc::new(Semaphore::new(1)),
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

// The producer owns the socket. A stopped browser cannot leave a search running.
// Move analysis can displace a pasted-game scan. Only one interactive
// request may wait for its physical cleanup, within the original deadline.
async fn progressive_permit(endpoint: &Endpoint, deadline: Instant)
    -> Option<tokio::sync::OwnedSemaphorePermit>
{
    if *endpoint.explicit.borrow() { return None; }
    if let Ok(permit) = endpoint.admission.clone().try_acquire_owned() {
        return Some(permit);
    }
    let _handoff = endpoint.scan_handoff.try_acquire().ok()?;
    endpoint.interrupt_scan.send(()).ok()?;
    let until = deadline.min(Instant::now() + Duration::from_secs(2));
    timeout_at(until, endpoint.admission.clone().acquire_owned()).await.ok()?.ok()
}

async fn progressive_browse(endpoint: Option<Endpoint>, fen: String, board: Chess, deadline: Instant)
    -> axum::response::Response
{
    use wire::EngineReply;
    let Some(endpoint) = endpoint else { return progressive_single(EngineReply::Unavailable); };
    let mut preempt = endpoint.preempt.subscribe();
    let Some(permit) = progressive_permit(&endpoint, deadline).await else {
        return progressive_single(EngineReply::Busy);
    };
    {
        let reservation = endpoint.explicit.borrow();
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
    let frames = futures_util::stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|bytes| (Ok::<_, std::convert::Infallible>(bytes), receiver))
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
        result = timeout_at(deadline, stream.write_all(&request)) => matches!(result, Ok(Ok(()))),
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
        if sender.try_send(progressive_frame(&reply)).is_err() || done { break false; }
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
    let reserved = endpoint.explicit.send_if_modified(|reserved| {
        if *reserved { return false; }
        *reserved = true;
        endpoint.preempt.send_replace(());
        true
    });
    if !reserved { return Err(Busy {}); }
    let reservation = ExplicitReservation(&endpoint.explicit);
    let admission = timeout_at(deadline, endpoint.admission.acquire()).await
        .map_err(|_| TimedOut {})?.map_err(|_| Unavailable {})?;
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

pub(crate) async fn spar_roots(
    endpoint: Option<&Endpoint>, fen:String, history:wire::PositionHistory,
    root:Option<String>, deadline:Instant,
) -> wire::SparRootsReply {
    let max = if root.is_some() {5000} else {wire::QUICK_MAX_MILLIS};
    background_roots(endpoint, fen, deadline, max, wire::ENGINE_REQUEST_BYTES, None,
        |remaining_ms| wire::EngineMode::SparRoots {history,root,remaining_ms}).await
}

pub(crate) async fn history_roots(
    endpoint: Option<&Endpoint>, fen:String, history:wire::PositionHistory,
    depth:u8, deadline:Instant,
) -> wire::SparRootsReply {
    let max = if depth == 12 {wire::PREVIEW_MILLIS} else {wire::CONFIRM_MILLIS};
    let interrupt = endpoint.map(|peer| peer.interrupt_scan.subscribe());
    background_roots(endpoint, fen, deadline, max, wire::HISTORY_REQUEST_BYTES, interrupt,
        |remaining_ms| wire::EngineMode::HistoryRoots {history,depth,remaining_ms}).await
}

async fn background_roots(
    endpoint: Option<&Endpoint>, fen:String, deadline:Instant, max:u16, limit:usize,
    interrupt:Option<watch::Receiver<()>>, mode:impl FnOnce(u16) -> wire::EngineMode,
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
    let displaced = async {
        match interrupt {
            Some(mut signal) => { let _ = signal.changed().await; }
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(displaced);
    let connected=tokio::select! {
        biased;
        _=&mut displaced=>return Reply::Busy {},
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
        _=&mut displaced=>Err(wire::QuickRootsReply::Busy {}),
        _=preempt.changed()=>Err(wire::QuickRootsReply::Busy {}),
        result=timeout_at(deadline,exchange(&mut stream,&request))=>result.unwrap_or(Err(wire::QuickRootsReply::TimedOut {})),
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
                    if paste {
                        let input = serde_json::from_value(serde_json::json!({
                            "fen":fen,"moves":[],"played":"e2e4","depth":12
                        }))?;
                        let reply = crate::paste_engine::run(Some(endpoint.clone()), input, deadline)
                            .await.map_err(|err| err.0)?;
                        Ok::<_, anyhow::Error>(reply.status().as_u16())
                    } else {
                        let history = wire::PositionHistory { start:fen.clone(), moves:vec![] };
                        Ok(match spar_roots(Some(&endpoint), fen.clone(), history, None, deadline).await {
                            Reply::Evaluated { .. } => 200,
                            Reply::TimedOut {} => 504,
                            _ => anyhow::bail!("unexpected Spar reply"),
                        })
                    }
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
        assert_eq!(observed, [200, 200, 504, 504]);
        Ok(())
    }

    #[tokio::test]
    async fn move_analysis_preempts_paste_scan_after_physical_cleanup() -> Result<()> {
        buffered_background_results().await?;
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("engine");
        let peer = tokio::net::UnixListener::bind(&path)?;
        let endpoint = Endpoint::at(path, dir.path().metadata()?.uid());
        let deadline = Instant::now() + Duration::from_secs(3);
        let client = endpoint.clone();
        let background = tokio::spawn(async move {
            history_roots(Some(&client), String::new(),
                wire::PositionHistory { start:String::new(), moves:vec![] }, 20, deadline).await
        });
        let (mut stream,_) = timeout_at(deadline, peer.accept()).await??;
        let request = wire::read_test_engine_request(&mut stream).await?;
        ensure!(matches!(request.mode,wire::EngineMode::HistoryRoots {depth:20,..}));
        let interactive = progressive_permit(&endpoint, deadline);
        tokio::pin!(interactive);
        assert!(poll_pending(interactive.as_mut()).await);
        assert_eq!(timeout_at(deadline, stream.read(&mut [0;1])).await??,0);
        assert!(poll_pending(interactive.as_mut()).await);
        assert!(progressive_permit(&endpoint, deadline).await.is_none());
        drop(stream);
        assert!(interactive.await.is_some());
        assert!(matches!(background.await?,wire::SparRootsReply::Busy{}));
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
