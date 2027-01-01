#[path = "../../../src/tactic_worker_protocol.rs"]
mod wire;

use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use serde_json::Value;
use std::{
    fs::{self, OpenOptions},
    os::unix::fs::FileTypeExt,
    path::{Path, PathBuf},
    time::Duration,
};
use tempo_stockfish_analysis::{
    Analysis, CacheFuture, CacheUnavailable, CachedAnalysis, Coverage, Error, Options, Request,
    Stockfish,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, BufReader},
    net::{UnixListener, UnixStream},
    sync::Semaphore,
    time::{Instant, sleep, sleep_until, timeout, timeout_at},
};
use wire::{Failure, Request as Message, Work};

const ENGINE_HANDSHAKE: Duration = Duration::from_millis(250);
const BUSY_DELIVERY: Duration = Duration::from_millis(25);
const ENGINE_CLEANUP_MARGIN: Duration = Duration::from_millis(50);

async fn request(path: &Path, message: &Message) -> Result<Value> {
    let deadline = if matches!(message, Message::Status) {
        Duration::from_millis(250)
    } else {
        Duration::from_secs(5)
    };
    timeout(deadline, request_frame(path, &wire::encode_frame(message)?)).await?
}

async fn request_frame(path: &Path, frame: &[u8]) -> Result<Value> {
    let mut stream = UnixStream::connect(path).await?;
    wire::send_frame(&mut stream, frame).await?;
    Ok(wire::read(&mut stream).await?)
}

fn accepted(reply: &Value) -> Result<()> {
    ensure!(
        reply["status"] == "ok",
        "Tempo did not accept the tactic worker request"
    );
    Ok(())
}

fn failure(error: Error) -> Failure {
    match error {
        Error::InvalidRequest { .. } => Failure::InvalidRequest,
        Error::Busy => Failure::Busy,
        Error::EngineUnavailable => Failure::EngineUnavailable,
        Error::Timeout => Failure::Timeout,
        Error::Cancelled => Failure::Cancelled,
        Error::Protocol => Failure::Protocol,
        Error::Incomplete => Failure::Incomplete,
    }
}

async fn report(path: &Path) -> Result<()> {
    let reply = request(path, &Message::Status).await?;
    accepted(&reply)?;
    println!("{}", reply["counts"]);
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Turn {
    Idle,
    Finished,
    Replay,
    QueueDeferred,
}

fn try_engine_admission(admission: &Semaphore) -> std::result::Result<tokio::sync::SemaphorePermit<'_>, tokio::sync::TryAcquireError> {
    admission.try_acquire().inspect_err(|_| {
        tempo_activity_wire::timing(tempo_activity_wire::Operation::StockfishAdmission,
            tempo_activity_wire::Outcome::Busy, Duration::ZERO);
    })
}

async fn turn(
    path: &Path,
    engine: &Stockfish,
    admission: &Semaphore,
    pending: &mut Option<Message>,
    offer: Message,
) -> Result<Turn> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut offered_root = None;
    let mut offered_history = None;
    let mut exchange_variation = false;
    let mut exchange_probe: Option<wire::ExchangeProbe> = None;
    let (work, mut root, mut followups, mut next_fen) = match pending.as_ref() {
        Some(Message::Submit {
            work,
            evidence,
            followups,
        }) => (
            work.clone(),
            Some(evidence.clone()),
            followups.clone(),
            None,
        ),
        Some(_) => unreachable!("Only an unresolved submission can outlive a turn"),
        None => {
            let mut reply = request(path, &offer).await?;
            accepted(&reply)?;
            let Some(work) = serde_json::from_value::<Option<Work>>(reply["work"].take())? else {
                return Ok(Turn::Idle);
            };
            ensure!(
                matches!(offer, Message::NextShared)
                    == matches!(work.kind, wire::FindingKind::Simple { .. }),
                "Tactic offer returned work from the other lane"
            );
            if let Some(evidence) = reply.get_mut("evidence") {
                (work, Some(evidence.take()), Vec::new(), None)
            } else if admission.available_permits() == 0 {
                return Ok(Turn::Idle);
            } else {
                offered_root = reply["root"].as_str().map(str::to_owned);
                offered_history = serde_json::from_value::<Option<wire::PositionHistory>>(
                    reply["history"].take(),
                )?;
                exchange_probe = serde_json::from_value(reply["exchange_probe"].take())?;
                ensure!(offered_root.is_some() || exchange_probe.is_some() || !matches!(work.kind, wire::FindingKind::Simple { .. }),
                    "Missing restricted tactic root");
                exchange_variation = reply["exchange_variation"] == true || exchange_probe.is_some();
                let fen = exchange_probe.as_ref().map_or_else(|| work.fen.clone(), |probe| probe.fen.clone());
                (work, None, Vec::new(), Some(fen))
            }
        }
    };
    let search_deadline = deadline - Duration::from_secs(5);
    let mut comparison = None;
    let failure = loop {
        if let Some(fen) = next_fen.take() {
            if Instant::now() + Duration::from_secs(5) > search_deadline {
                break Failure::Timeout;
            }
            let Ok(permit) = try_engine_admission(admission) else {
                break Failure::Busy;
            };
            let (depth, coverage) = if let Some(probe) = exchange_probe.take() {
                (work.depth, Coverage::BestOf { moves: probe.roots })
            } else if let Some(movement) = offered_root.take() {
                (work.depth, Coverage::Moves { moves: vec![movement] })
            } else if let Some(moves) = comparison.take() {
                (wire::FORK_COMPARISON_DEPTH, Coverage::Moves { moves })
            } else {
                let depth = if matches!(work.kind, wire::FindingKind::Simple { .. }) {
                    wire::TACTIC_QUALIFICATION_DEPTH
                } else {
                    work.depth
                };
                (depth, Coverage::All {})
            };
            let search = evaluate_roots(
                engine, &fen, depth, coverage, offered_history.take(), exchange_variation,
            ).await;
            drop(permit);
            let mut evidence = match search? {
                Ok(evidence) => evidence,
                Err(failure) => break failure,
            };
            if root.is_some() {
                followups.push(wire::ScoredPosition { fen, evidence });
            } else {
                if exchange_variation {
                    let variation = evidence["lines"][0]
                        .as_object_mut()
                        .and_then(|line| line.remove("variation"))
                        .context("Missing exchange root variation")?;
                    followups.push(wire::ScoredPosition { fen, evidence: variation });
                }
                root = Some(evidence);
            }
        }
        let submission = pending.insert(Message::Submit {
            work: work.clone(),
            evidence: root.as_ref().context("Missing initial evidence")?.clone(),
            followups: followups.clone(),
        });
        let Ok(frame) = wire::encode_frame(submission) else {
            *pending = None;
            break Failure::InvalidRequest;
        };
        let reply = timeout_at(search_deadline, request_frame(path, &frame)).await;
        let Ok(Ok(value)) = reply else {
            return Ok(Turn::Replay);
        };
        let Ok(reply) = serde_json::from_value::<wire::SubmitReply>(value) else {
            return Ok(Turn::Replay);
        };
        if matches!(reply, wire::SubmitReply::QueueDeferred) {
            if matches!(work.kind, wire::FindingKind::Simple { .. }) {
                *pending = None;
                break Failure::Busy;
            }
            return Ok(Turn::QueueDeferred);
        }
        *pending = None;
        match reply {
            wire::SubmitReply::Ok { .. } | wire::SubmitReply::StaleWork => {
                return Ok(Turn::Finished);
            }
            wire::SubmitReply::Retry { error } => break error,
            wire::SubmitReply::NeedPosition { fen }
                if followups.len() < wire::TACTIC_FOLLOWUP_LIMIT =>
            {
                next_fen = Some(fen);
            }
            wire::SubmitReply::NeedForkComparison { roots } if followups.is_empty() => {
                comparison = Some(roots);
                next_fen = Some(work.fen.clone());
            }
            _ => break Failure::InvalidEvidence,
        }
    };
    let retry = Message::Retry {
        work,
        error: failure,
    };
    accepted(&timeout_at(deadline, request(path, &retry)).await??)?;
    Ok(Turn::Finished)
}

struct PublicationSlot {
    pending: Option<Message>,
    ready: Instant,
    idle: bool,
}

async fn run_publication(
    path: &Path,
    engine: &Stockfish,
    admission: &Semaphore,
    drain: bool,
) -> Result<()> {
    let mut slots = [(); 2].map(|()| PublicationSlot {
        pending: None,
        ready: Instant::now(),
        idle: false,
    });
    let mut preferred = 0;
    loop {
        let now = Instant::now();
        let Some(lane) = [preferred, 1 - preferred]
            .into_iter()
            .find(|&lane| slots[lane].ready <= now)
        else {
            sleep_until(slots[0].ready.min(slots[1].ready)).await;
            continue;
        };
        preferred = 1 - lane;
        let slot = &mut slots[lane];
        let offer = if lane == 0 { Message::NextShared } else { Message::NextRetained };
        let result = turn(path, engine, admission, &mut slot.pending, offer).await;
        slot.idle = matches!(result, Ok(Turn::Idle));
        let delay = match result {
            Ok(Turn::Finished) => Duration::ZERO,
            Ok(Turn::QueueDeferred) => Duration::from_millis(250),
            Ok(Turn::Replay) => Duration::from_secs(2),
            Ok(Turn::Idle) => Duration::from_secs(5),
            Err(error) if drain => return Err(error),
            Err(error) => {
                eprintln!("{error:#}");
                Duration::from_secs(30)
            }
        };
        let settled_at = Instant::now();
        slot.ready = settled_at + delay;
        // A turn on the other lane can outlast an earlier empty offer.
        if drain && slots.iter().all(|slot| slot.idle && settled_at < slot.ready) {
            return Ok(());
        }
    }
}

async fn evaluate_roots(
    engine: &Stockfish,
    fen: &str,
    depth: u8,
    coverage: Coverage,
    history: Option<wire::PositionHistory>,
    exchange_variation: bool,
) -> Result<Result<Value, Failure>> {
    let analysis = match history {
        Some(history) => engine.analyze_with_history(
            Request { fen: history.start, options: Options { depth, coverage } },
            &history.moves,
            fen,
        ).await,
        None => engine.analyze(Request {
            fen: fen.to_owned(),
            options: Options { depth, coverage },
        }).await,
    };
    let analysis = match analysis {
        Ok(analysis @ Analysis::Evaluated { .. }) => analysis,
        Ok(Analysis::Terminal { .. }) => return Ok(Err(Failure::InvalidEvidence)),
        Err(error) => return Ok(Err(failure(error))),
    };
    let mut evidence = serde_json::to_value(analysis)?;
    for line in evidence["lines"]
        .as_array_mut()
        .context("Missing scored roots")?
    {
        if exchange_variation {
            line["variation"].as_array_mut().context("Invalid scored variation")?.truncate(14);
        } else {
            line.as_object_mut().context("Invalid scored root")?.remove("variation");
        }
    }
    Ok(Ok(evidence))
}

// One disposable annotation job on the independently admitted host batch.
async fn glyph_turn(path: &Path, engine: &Stockfish, admission: &Semaphore) -> Result<bool> {
    let mut reply = request(path, &Message::GlyphNext).await?;
    accepted(&reply)?;
    let Some(work) = serde_json::from_value::<Option<wire::GlyphWork>>(reply["work"].take())?
    else {
        return Ok(false);
    };
    let Ok(_permit) = try_engine_admission(admission) else {
        return Ok(false);
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut frame = None;
    if work.cached_engine.is_none()
        && let Some(fen) = &work.fen
    {
        frame = glyph_frame(engine, fen, deadline, 0).await?;
    }
    let mut defense = None;
    if (work.cached_engine.is_some() || frame.is_some())
        && let Some(fen) = &work.defense_fen
        && let Some(evidence) = glyph_frame(engine, fen, deadline, 2).await?
    {
        if work
            .cached_engine
            .as_deref()
            .is_some_and(|cached| evidence["engine"].as_str() != Some(cached))
            && let Some(root_fen) = &work.fen
        {
            frame = glyph_frame(engine, root_fen, deadline, 0).await?;
        }
        defense = Some(wire::ScoredPosition {
            fen: fen.clone(),
            evidence,
        });
    }
    accepted(
        &request(
            path,
            &Message::GlyphSubmit {
                work,
                frame,
                defense,
            },
        )
        .await?,
    )?;
    Ok(true)
}

async fn glyph_frame(
    engine: &Stockfish,
    fen: &str,
    deadline: Instant,
    pv_plies: usize,
) -> Result<Option<Value>> {
    if Instant::now() >= deadline {
        return Ok(None);
    }
    let request = Request {
        fen: fen.to_owned(),
        options: Options {
            depth: 10,
            coverage: Coverage::All {},
        },
    };
    let Ok(analysis @ Analysis::Evaluated { .. }) = engine
        .analyze_until(request, tokio::time::sleep_until(deadline))
        .await
    else {
        return Ok(None);
    };
    let mut evidence = serde_json::to_value(analysis)?;
    if let Some(lines) = evidence["lines"].as_array_mut() {
        for line in lines {
            if pv_plies == 0 {
                line.as_object_mut()
                    .context("Invalid scored root")?
                    .remove("variation");
            } else if let Some(variation) = line["variation"].as_array_mut() {
                variation.truncate(pv_plies);
            }
        }
    }
    Ok(Some(evidence))
}

fn bind_engine(database: &Path, path: &Path) -> Result<UnixListener> {
    wire::private_directory_owner(database)?;
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => fs::remove_file(path)?,
        Ok(_) => anyhow::bail!("Opening engine path is occupied"),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    Ok(UnixListener::bind(path)?)
}

#[derive(Clone, Copy)]
enum EngineService {
    Analysis,
    Review,
    Impact,
    Lesson,
    Verification,
}

impl EngineService {
    fn accepts(self, mode: &wire::EngineMode) -> bool {
        use wire::EngineMode::{HistoryRoots, QuickRootPair, QuickRoots};
        match self {
            Self::Analysis => !matches!(mode, wire::EngineMode::LessonLines { .. } | QuickRootPair { .. } | HistoryRoots { .. }),
            Self::Review => matches!(mode, HistoryRoots { depth:12 | 20, .. }),
            Self::Lesson => matches!(mode, wire::EngineMode::LessonLines { .. }),
            Self::Impact => matches!(mode, HistoryRoots { depth: 12 | 16 | 18, .. }),
            Self::Verification => matches!(mode, QuickRoots { .. } | QuickRootPair { .. }),
        }
    }
}

async fn serve_engine(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    engine: &Stockfish,
    admission: &Semaphore,
    service: EngineService,
    accepted_at: Instant,
) -> Result<()> {
    use wire::{EngineMode, EngineReply};
    let mut reader = BufReader::new(&mut stream);
    let mut input = Vec::new();
    // The request is one line. The client keeps its write side open so EOF
    // during search signals abandonment, including an HTTP disconnect.
    timeout_at(
        accepted_at + ENGINE_HANDSHAKE,
        (&mut reader)
            .take((wire::HISTORY_REQUEST_BYTES + 1) as u64)
            .read_until(b'\n', &mut input),
    )
    .await??;
    ensure!(
        input.len() <= wire::HISTORY_REQUEST_BYTES && input.last() == Some(&b'\n'),
        "Invalid opening analysis frame"
    );
    let request: wire::EngineRequest = serde_json::from_slice(&input)?;
    ensure!(input.len() <= wire::ENGINE_REQUEST_BYTES ||
        matches!(request.mode, EngineMode::HistoryRoots { .. }), "Oversized engine request");
    ensure!(service.accepts(&request.mode), "Unsupported engine operation");
    let coverage = match &request.mode {
        EngineMode::TopFive => Coverage::Top { count: 5 },
        EngineMode::ScoredRoots | EngineMode::LineReviewRoots => Coverage::All {},
        EngineMode::MoveAnalysisRoots => {
            drop(reader);
            return progressive_roots(stream, engine, admission, request.fen, accepted_at).await;
        }
        EngineMode::LessonLines { remaining_ms } => {
            let deadline = accepted_at + Duration::from_millis(u64::from((*remaining_ms).min(5000)));
            ensure!(deadline.saturating_duration_since(Instant::now()) > ENGINE_CLEANUP_MARGIN);
            let Ok(_permit) = try_engine_admission(admission) else { return Ok(()) };
            let result = engine.analyze_before(Request {
                fen: request.fen,
                options: Options { coverage: Coverage::Top { count: 2 }, depth: 14 },
            }, (deadline - ENGINE_CLEANUP_MARGIN).into_std(), async {
                let _ = reader.read_u8().await;
            }).await;
            drop(reader);
            if let Ok(Analysis::Evaluated { lines, depth: 14, .. }) = result {
                let paths: Vec<Vec<String>> = lines.into_iter()
                    .map(|line| line.variation.into_iter().take(15).collect()).collect();
                timeout_at(deadline, wire::send(&mut stream, &paths)).await??;
            }
            return Ok(());
        }
        EngineMode::CompareReplies { moves, remaining_ms } => {
            let budget = Duration::from_millis(u64::from((*remaining_ms).min(wire::REPLY_COMPARISON_MAX_MILLIS)));
            let deadline = accepted_at + budget;
            let result = if deadline.saturating_duration_since(Instant::now()) <= ENGINE_CLEANUP_MARGIN {
                wire::ReplyComparison::Unavailable
            } else {
                compare_replies(engine, admission, request.fen, moves, &mut reader, deadline).await
            };
            drop(reader);
            timeout_at(deadline, wire::send(&mut stream, &result)).await??;
            return Ok(());
        }
        EngineMode::QuickRoots { remaining_ms } => {
            let budget =
                Duration::from_millis(u64::from((*remaining_ms).min(wire::QUICK_MAX_MILLIS)));
            let deadline = accepted_at + budget;
            let response = if budget > ENGINE_CLEANUP_MARGIN {
                quick_roots(engine, admission, request.fen, &mut reader, deadline).await
            } else {
                wire::QuickRootsReply::TimedOut {}
            };
            drop(reader);
            timeout_at(deadline, wire::send(&mut stream, &response)).await??;
            return Ok(());
        }
        EngineMode::SparRoots { history, remaining_ms, .. } |
        EngineMode::HistoryRoots { history, remaining_ms, .. } => {
            use wire::SparRootsReply as Reply;
            let (coverage, depth, quick, max, plies) = match &request.mode {
                EngineMode::HistoryRoots { depth: 12, .. } =>
                    (Coverage::All {}, 12, None, wire::PREVIEW_MILLIS, 1024),
                EngineMode::HistoryRoots { depth: depth @ (16 | 18 | 20), .. } =>
                    (Coverage::All {}, *depth, None, wire::CONFIRM_MILLIS, 1024),
                EngineMode::SparRoots { root:Some(movement), .. } =>
                    (Coverage::Moves { moves: vec![movement.clone()] }, wire::FORK_COMPARISON_DEPTH, None, 5000, 128),
                EngineMode::SparRoots { root:None, .. } =>
                    (Coverage::All {}, wire::QUICK_MAX_DEPTH, Some(wire::QUICK_MIN_DEPTH), wire::QUICK_MAX_MILLIS, 128),
                _ => anyhow::bail!("Invalid history analysis profile"),
            };
            let deadline = accepted_at + Duration::from_millis(u64::from((*remaining_ms).min(max)));
            let response = if history.moves.len() > plies || deadline.saturating_duration_since(Instant::now()) <= ENGINE_CLEANUP_MARGIN {
                Reply::TimedOut {}
            } else if let Ok(_permit) = try_engine_admission(admission) {
                let result = engine.report_roots_until(
                    Request {fen:history.start.clone(),options:Options{coverage,depth}},
                    &history.moves, &request.fen, quick, (deadline - ENGINE_CLEANUP_MARGIN).into_std(),
                    async { let _ = reader.read_u8().await; },
                ).await;
                match result {
                    Ok(Analysis::Evaluated { engine,depth,lines }) => Reply::Evaluated {
                        engine, depth, lines:lines.into_iter().map(|mut line| {
                            line.variation.truncate(8);
                            wire::ReplyLine {first_move:line.first_move, score:wire_score(&line.score), variation:line.variation}
                        }).collect(),
                    },
                    Ok(Analysis::Terminal { .. }) | Err(Error::InvalidRequest { .. }) => Reply::Invalid {},
                    Err(Error::Busy) => Reply::Busy {},
                    Err(Error::Timeout) => Reply::TimedOut {},
                    Err(Error::Incomplete) => Reply::Incomplete {},
                    Err(Error::Protocol) => Reply::Malformed {},
                    Err(_) => Reply::Unavailable {},
                }
            } else { Reply::Busy {} };
            drop(reader);
            timeout_at(deadline, wire::send(&mut stream,&response)).await??;
            return Ok(());
        }
        EngineMode::QuickRootPair {
            second_fen,
            remaining_ms,
        } => {
            let budget =
                Duration::from_millis(u64::from((*remaining_ms).min(wire::QUICK_MAX_MILLIS)));
            let deadline = accepted_at + budget;
            use wire::QuickRootPairReply::{Compared, Failure};
            let response = if budget <= ENGINE_CLEANUP_MARGIN {
                Failure(wire::QuickRootsReply::TimedOut {})
            } else if let Ok(_permit) = try_engine_admission(admission) {
                let result = engine
                    .quick_root_pair_until(
                        [request.fen, second_fen.clone()],
                        (deadline - ENGINE_CLEANUP_MARGIN).into_std(),
                        wire::QUICK_MIN_DEPTH..=wire::QUICK_MAX_DEPTH,
                        async {
                            let _ = reader.read_u8().await;
                        },
                    )
                    .await;
                match result {
                    Ok(frames) => Compared {
                        frames: frames.map(|frame| quick_engine_reply(Ok(frame))),
                    },
                    Err(error) => Failure(quick_engine_reply(Err(error))),
                }
            } else {
                Failure(wire::QuickRootsReply::Busy {})
            };
            drop(reader);
            timeout_at(deadline, wire::send(&mut stream, &response)).await??;
            return Ok(());
        }
        EngineMode::ThreatPair { second_fen, remaining_ms } => {
            let budget = Duration::from_millis(u64::from((*remaining_ms).min(wire::THREAT_MAX_MILLIS)));
            let deadline = accepted_at + budget;
            let response = threat_pair(
                engine, admission, [request.fen, second_fen.clone()], &mut reader, deadline,
            ).await;
            drop(reader);
            timeout_at(deadline, wire::send(&mut stream, &response)).await??;
            return Ok(());
        }
    };
    let deadline = accepted_at + Duration::from_secs(5);
    let reply = match try_engine_admission(admission) {
        Err(_) => EngineReply::Busy,
        Ok(_permit) => {
            let cancel = async { let _ = timeout_at(deadline, reader.read_u8()).await; };
            let result = engine.analyze_until(
                Request {
                    fen: request.fen,
                    options: Options {
                        coverage,
                        depth: if matches!(request.mode, EngineMode::LineReviewRoots) {
                            wire::LINE_REVIEW_DEPTH
                        } else {
                            Options::default().depth
                        },
                    },
                },
                cancel,
            ).await;
            match result {
                Ok(Analysis::Evaluated {
                    engine,
                    depth,
                    lines,
                }) => {
                    if matches!(request.mode, EngineMode::TopFive) {
                        EngineReply::Ranked {
                            first_moves: lines.into_iter().map(|line| line.first_move).collect(),
                        }
                    } else {
                        EngineReply::Evaluated {
                            engine,
                            depth,
                            lines: wire_roots(lines),
                        }
                    }
                }
                Ok(Analysis::Terminal { .. }) => EngineReply::Terminal,
                Err(Error::Busy) => EngineReply::Busy,
                Err(_) => EngineReply::Unavailable,
            }
        }
    };
    timeout_at(deadline, wire::send(&mut stream, &reply)).await??;
    Ok(())
}

// One search, at most six intermediate frames and one terminal reply.
async fn progressive_roots(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    engine: &Stockfish,
    admission: &Semaphore,
    fen: String,
    accepted_at: Instant,
) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    use wire::EngineReply;
    let deadline = accepted_at + Duration::from_secs(wire::MOVE_ANALYSIS_SECONDS);
    let Ok(permit) = try_engine_admission(admission) else {
        timeout_at(deadline, wire::send(&mut stream, &EngineReply::Busy)).await??;
        return Ok(());
    };
    let (mut reader, mut writer) = tokio::io::split(stream);
    let (sender, mut frames) = tokio::sync::mpsc::channel(6);
    let (cancel, cancelled) = tokio::sync::oneshot::channel();
    let search = engine.score_roots_until(fen, wire::MOVE_ANALYSIS_DEPTH,
        (deadline - ENGINE_CLEANUP_MARGIN).into_std(), sender, async {
            tokio::select! {
                _ = reader.read_u8() => {}
                _ = cancelled => {}
            }
        });
    tokio::pin!(search);
    let final_frame = loop {
        tokio::select! {
            biased;
            Some(frame) = frames.recv() => {
                let reply = progressive_reply(Ok(frame));
                let delivery = async {
                    let mut bytes = wire::encode_frame(&reply)?;
                    bytes.push(b'\n');
                    timeout_at(deadline, writer.write_all(&bytes)).await??;
                    Ok::<(), anyhow::Error>(())
                }.await;
                if let Err(error) = delivery {
                    let _ = cancel.send(());
                    let _ = search.await;
                    return Err(error);
                }
            }
            result = &mut search => break progressive_reply(result),
        }
    };
    // The worker can finish between polling the channel and its result.
    while let Ok(frame) = frames.try_recv() {
        let mut bytes = wire::encode_frame(&progressive_reply(Ok(frame)))?;
        bytes.push(b'\n');
        timeout_at(deadline, writer.write_all(&bytes)).await??;
    }
    // Release physical admission before EOF acknowledges cancellation to
    // the application. The search future has already reaped its child.
    drop(permit);
    timeout_at(deadline, wire::send(&mut writer, &final_frame)).await??;
    Ok(())
}

fn progressive_reply(result: std::result::Result<Analysis, Error>) -> wire::EngineReply {
    match result {
        Ok(Analysis::Evaluated { engine, depth, lines }) =>
            wire::EngineReply::Evaluated { engine, depth, lines: wire_roots(lines) },
        Ok(Analysis::Terminal { .. }) => wire::EngineReply::Terminal,
        Err(Error::Busy) => wire::EngineReply::Busy,
        Err(_) => wire::EngineReply::Unavailable,
    }
}

async fn compare_replies(
    engine: &Stockfish,
    admission: &Semaphore,
    fen: String,
    moves: &[String; 2],
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
    deadline: Instant,
) -> wire::ReplyComparison {
    use wire::ReplyComparison;
    if moves[0] == moves[1] {
        return ReplyComparison::Unavailable;
    }
    let Ok(_permit) = try_engine_admission(admission) else {
        return ReplyComparison::Busy;
    };
    let result = engine
        .analyze_before(
            Request {
                fen,
                options: Options {
                    coverage: Coverage::All {},
                    depth: wire::REPLY_COMPARISON_DEPTH,
                },
            },
            (deadline - ENGINE_CLEANUP_MARGIN).into_std(),
            async {
                let _ = reader.read_u8().await;
            },
        )
        .await;
    match result {
        Ok(Analysis::Evaluated {
            engine,
            depth,
            lines,
        }) => {
            let Some(top) = lines.first() else {
                return ReplyComparison::Unavailable;
            };
            let best = wire::Root {
                first_move: top.first_move.clone(),
                score: wire_score(&top.score),
            };
            let lines: Vec<_> = lines
                .into_iter()
                .filter(|line| moves.contains(&line.first_move))
                .map(|line| wire::ReplyLine {
                    first_move: line.first_move,
                    score: wire_score(&line.score),
                    variation: line
                        .variation
                        .into_iter()
                        .take(wire::REPLY_COMPARISON_PLIES)
                        .collect(),
                })
                .collect();
            if lines.len() != moves.len() {
                return ReplyComparison::Unavailable;
            }
            ReplyComparison::Evaluated {
                engine,
                depth,
                best,
                lines,
            }
        }
        Err(Error::Busy) => ReplyComparison::Busy,
        _ => ReplyComparison::Unavailable,
    }
}

async fn quick_roots(
    engine: &Stockfish,
    admission: &Semaphore,
    fen: String,
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
    deadline: Instant,
) -> wire::QuickRootsReply {
    use wire::QuickRootsReply;
    let Ok(_permit) = try_engine_admission(admission) else {
        return QuickRootsReply::Busy {};
    };
    let result = engine
        .quick_roots_until(
            fen,
            (deadline - ENGINE_CLEANUP_MARGIN).into_std(),
            wire::QUICK_MIN_DEPTH..=wire::QUICK_MAX_DEPTH,
            async {
                let _ = reader.read_u8().await;
            },
        )
        .await;
    quick_engine_reply(result)
}

async fn threat_pair(
    engine: &Stockfish,
    admission: &Semaphore,
    fens: [String; 2],
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
    deadline: Instant,
) -> wire::ThreatPairReply {
    use wire::ThreatPairReply::{Busy, Evaluated, Unavailable};
    if deadline.saturating_duration_since(Instant::now()) <= ENGINE_CLEANUP_MARGIN {
        return Unavailable;
    }
    let Ok(_permit) = try_engine_admission(admission) else { return Busy };
    let result = engine.best_pair_until(
        fens, wire::THREAT_DEPTH, (deadline - ENGINE_CLEANUP_MARGIN).into_std(), async {
            let _ = reader.read_u8().await;
        },
    ).await;
    match result {
        Ok(frames) => {
            let best = frames.map(|frame| match frame {
                Analysis::Evaluated { mut lines, .. } => lines.pop().map(wire_root),
                Analysis::Terminal { .. } => None,
            });
            match best {
                [Some(first), Some(second)] => Evaluated { roots: [first, second] },
                _ => Unavailable,
            }
        }
        Err(Error::Busy) => Busy,
        Err(_) => Unavailable,
    }
}

fn quick_engine_reply(result: Result<Analysis, Error>) -> wire::QuickRootsReply {
    use wire::QuickRootsReply;
    match result {
        Ok(Analysis::Evaluated {
            engine,
            depth,
            lines,
        }) => QuickRootsReply::Evaluated {
            engine,
            depth,
            lines: wire_roots(lines),
        },
        Ok(Analysis::Terminal { .. }) | Err(Error::InvalidRequest { .. }) => {
            QuickRootsReply::Invalid {}
        }
        Err(Error::Busy) => QuickRootsReply::Busy {},
        Err(Error::EngineUnavailable | Error::Cancelled) => QuickRootsReply::Unavailable {},
        Err(Error::Timeout) => QuickRootsReply::TimedOut {},
        Err(Error::Protocol) => QuickRootsReply::Malformed {},
        Err(Error::Incomplete) => QuickRootsReply::Incomplete {},
    }
}

fn wire_roots(lines: Vec<tempo_stockfish_analysis::Line>) -> Vec<wire::Root> {
    lines.into_iter().map(wire_root).collect()
}

fn wire_root(line: tempo_stockfish_analysis::Line) -> wire::Root {
    wire::Root {
        first_move: line.first_move,
        score: wire_score(&line.score),
    }
}

fn wire_score(score: &tempo_stockfish_analysis::Score) -> wire::Score {
    use tempo_stockfish_analysis::{Score, Side};
    match *score {
        Score::Centipawns { white } => wire::Score::Centipawns { white },
        Score::Mate { ref winner, moves } => wire::Score::Mate {
            winner: match winner {
                Side::White => wire::Side::White,
                Side::Black => wire::Side::Black,
            },
            moves,
        },
    }
}

async fn reject_busy(mut stream: impl AsyncWrite + Unpin, accepted_at: Instant) -> Result<()> {
    // All engine reply types decode this status. The caller owns the stream
    // and drops it on disconnect, expiry or cancellation.
    timeout_at(
        accepted_at + BUSY_DELIVERY,
        wire::send(&mut stream, &wire::EngineReply::Busy),
    )
    .await??;
    Ok(())
}

async fn accept_engine(
    listener: UnixListener,
    engine: Stockfish,
    admission: std::sync::Arc<Semaphore>,
    connections: std::sync::Arc<Semaphore>,
    service: EngineService,
) {
    while let Ok((stream, _)) = listener.accept().await {
        let accepted_at = Instant::now();
        let Ok(connection) = connections.clone().try_acquire_owned() else {
            // At most one rejection is in flight. This socket never
            // takes a handshake or engine permit.
            let _ = reject_busy(stream, accepted_at).await;
            continue;
        };
        let engine = engine.clone();
        let admission = admission.clone();
        tokio::spawn(async move {
            let _connection = connection;
            let _ = serve_engine(stream, &engine, &admission, service, accepted_at).await;
        });
    }
}

struct ManagedCache(PathBuf);

impl tempo_stockfish_analysis::AnalysisCache for ManagedCache {
    fn get(&self, key: String, until: std::time::Instant) -> CacheFuture<'_, Option<CachedAnalysis>> {
        Box::pin(async move {
            let expires = wire::cache_expires(until.saturating_duration_since(std::time::Instant::now()))
                .map_err(|_| CacheUnavailable)?;
            let frame = wire::encode_frame(&Message::CacheGet { key, expires })
                .map_err(|_| CacheUnavailable)?;
            let value = request_frame(&self.0, &frame).await.map_err(|_| CacheUnavailable)?;
            serde_json::from_value(value).map_err(|_| CacheUnavailable)
        })
    }

    fn put(&self, key: String, frame: Analysis, until: std::time::Instant) -> CacheFuture<'_, ()> {
        Box::pin(async move {
            let expires = wire::cache_expires(until.saturating_duration_since(std::time::Instant::now()))
                .map_err(|_| CacheUnavailable)?;
            let frame = serde_json::to_value(frame).map_err(|_| CacheUnavailable)?;
            let bytes = wire::encode_frame(&Message::CachePut { key, frame, expires })
                .map_err(|_| CacheUnavailable)?;
            let reply = request_frame(&self.0, &bytes).await.map_err(|_| CacheUnavailable)?;
            reply.is_null().then_some(()).ok_or(CacheUnavailable)
        })
    }
}

fn managed_engine(executable: PathBuf, database: &Path) -> Stockfish {
    Stockfish::new(executable).with_cache(std::sync::Arc::new(ManagedCache(
        wire::stockfish_cache_path(database),
    )))
}

#[cfg(test)]
fn engine_slot(executable: PathBuf) -> (Stockfish, std::sync::Arc<Semaphore>) {
    // A fresh Stockfish owns its inner permit as well as this worker admission.
    (Stockfish::new(executable), std::sync::Arc::new(Semaphore::new(1)))
}

fn start_engine_listener(
    database: &Path,
    path: &Path,
    engine: Stockfish,
    service: EngineService,
) -> Result<()> {
    let listener = bind_engine(database, path)?;
    let admission = std::sync::Arc::new(Semaphore::new(1));
    // One running request and one bounded handshake can coexist.
    let connections = std::sync::Arc::new(Semaphore::new(2));
    tokio::spawn(accept_engine(listener, engine, admission, connections, service));
    Ok(())
}

fn start_watch_engines(
    database: &Path,
    engine: &Stockfish,
) {
    if let Err(error) = start_engine_listener(
        database,
        &wire::review_path(database),
        engine.separate_lane(),
        EngineService::Review,
    ) {
        eprintln!("Game review unavailable: {error:#}");
    }
    if let Err(error) = start_engine_listener(
        database,
        &wire::engine_path(database),
        engine.separate_lane(),
        EngineService::Analysis,
    ) {
        eprintln!("Opening analysis unavailable: {error:#}");
    }
    if let Err(error) = start_engine_listener(
        database,
        &wire::verification_path(database),
        engine.separate_lane(),
        EngineService::Verification,
    ) {
        eprintln!("Authored tactic verification unavailable: {error:#}");
    }
    if let Err(error) = start_engine_listener(
        database,
        &wire::impact_path(database),
        engine.separate_lane(),
        EngineService::Impact,
    ) {
        eprintln!("Tactical impact analysis unavailable: {error:#}");
    }
    if let Err(error) = start_engine_listener(
        database,
        &wire::lesson_path(database),
        engine.separate_lane(),
        EngineService::Lesson,
    ) {
        eprintln!("Tactical lesson analysis unavailable: {error:#}");
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (operation, database, executable) = match args.as_slice() {
        [operation, database] if operation == "status" || operation == "glyph-status" => {
            (operation, database, None)
        }
        [operation, database, executable]
            if matches!(
                operation.as_str(),
                "drain" | "watch" | "glyph-drain" | "glyph-watch"
            ) =>
        {
            (operation, database, Some(PathBuf::from(executable)))
        }
        _ => anyhow::bail!(
            "usage: tempo-tactic-worker (status|glyph-status) DATABASE | (drain|watch|glyph-drain|glyph-watch) DATABASE STOCKFISH"
        ),
    };
    let database = fs::canonicalize(database)?;
    let path = wire::socket_path(&database);
    let status = wire::status_path(&database);
    let Some(executable) = executable else {
        if operation == "glyph-status" {
            let reply = request(&wire::glyph_path(&database), &Message::GlyphStatus).await?;
            accepted(&reply)?;
            println!("{}", reply["counts"]);
            return Ok(());
        }
        return report(&status).await;
    };
    let glyph_batch = matches!(operation.as_str(), "glyph-drain" | "glyph-watch");
    let lock_file = if glyph_batch {
        "glyph-batch.lock"
    } else {
        "worker.lock"
    };
    let _lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_file_name(lock_file))?;
    _lock
        .try_lock_exclusive()
        .context("Another tactic worker owns this database")?;
    let _activity = tempo_activity_wire::forward(
        tempo_activity_wire::socket_path(&database),
        if glyph_batch { tempo_activity_wire::Source::GlyphWorker } else { tempo_activity_wire::Source::TacticWorker },
    );
    if glyph_batch {
        let engine = managed_engine(executable.clone(), &database);
        let slot = Semaphore::new(1);
        loop {
            match glyph_turn(&wire::glyph_path(&database), &engine, &slot).await {
                Ok(true) => sleep(Duration::from_millis(100)).await,
                Ok(false) if operation == "glyph-drain" => return Ok(()),
                Ok(false) => sleep(Duration::from_secs(5)).await,
                Err(error) if operation == "glyph-drain" => return Err(error),
                Err(error) => {
                    eprintln!("Move glyph batch: {error:#}");
                    sleep(Duration::from_secs(5)).await;
                }
            }
        }
    }
    let engine = managed_engine(executable.clone(), &database);
    let admission = Semaphore::new(1);
    if operation == "watch" {
        start_watch_engines(&database, &engine);
    }
    let drain = operation == "drain";
    run_publication(&path, &engine, &admission, drain).await?;
    if drain {
        return report(&status).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn absent_cache_socket_reports_failure_and_delivers_fresh_evidence() -> Result<()> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        use tempo_activity_wire::{Event, Operation, Outcome};

        struct Scratch(PathBuf);

        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let path = std::env::temp_dir().join(format!("tempo-absent-cache-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        let scratch = Scratch(path);
        let executable = scratch.0.join("stockfish");
        fs::write(&executable, r#"#!/bin/sh
printf 'id name Stockfish fixture\nuciok\n'
while IFS= read -r line; do
    case "$line" in
        isready) printf 'readyok\n' ;;
        'go depth 10') printf 'info depth 10 multipv 1 score cp 25 pv e2e4\nbestmove e2e4\n' ;;
    esac
done
"#)?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
        let (_registration, events) = tempo_activity_wire::register().context("Activity already registered")?;
        let analysis = managed_engine(executable, &scratch.0.join("tempo.db"))
            .analyze(Request {
                fen: "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1".into(),
                options: Options { depth: 10, coverage: Coverage::Top { count: 1 } },
            })
            .await.map_err(|error| anyhow::anyhow!("fresh search failed: {error:?}"))?;
        assert!(matches!(analysis, Analysis::Evaluated { depth: 10, ref lines, .. }
            if lines.len() == 1 && lines[0].first_move == "e2e4"));
        let cache_timings: Vec<_> = events.try_iter().filter_map(|event| match event {
            Event::Timing(timing)
                if matches!(timing.operation, Operation::StockfishCacheLookupDelivery | Operation::StockfishCacheWriteDelivery)
                => Some((timing.operation, timing.outcome)),
            _ => None,
        }).collect();
        assert!(cache_timings.contains(&(Operation::StockfishCacheLookupDelivery, Outcome::Failed)));
        assert!(cache_timings.contains(&(Operation::StockfishCacheWriteDelivery, Outcome::Failed)));
        Ok(())
    }

    #[tokio::test]
    async fn qualification_reuses_the_same_search_across_games() -> Result<()> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

        struct Scratch(PathBuf);

        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let scratch = std::env::temp_dir().join(format!("tempo-qualify-cache-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&scratch)?;
        let scratch = Scratch(scratch);
        let database = scratch.0.join("tempo.db");
        let work_path = wire::socket_path(&database);
        fs::DirBuilder::new().mode(0o700).create(work_path.parent().unwrap())?;
        let publication = UnixListener::bind(&work_path)?;
        let cache = UnixListener::bind(wire::stockfish_cache_path(&database))?;
        let executable = scratch.0.join("stockfish");
        fs::write(&executable, r#"#!/bin/sh
printf 'id name Stockfish qualification fixture\nuciok\n'
while IFS= read -r line; do
    case "$line" in
        isready) printf 'readyok\n' ;;
        go*)
            printf 'search\n' >> "${0%/*}/searches"
            set -- $line
            printf 'info depth %s multipv 1 score cp 20 pv e2e4\nbestmove e2e4\n' "$3"
            ;;
    esac
done
"#)?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;

        let search_log = scratch.0.join("searches");
        let qualify = async {
            let admission = Semaphore::new(1);
            for searches in [1, 1, 2] {
                // Separate engine instances force the second game to use the socket.
                let engine = managed_engine(executable.clone(), &database);
                let mut pending = None;
                assert_eq!(
                    turn(&work_path, &engine, &admission, &mut pending, Message::NextShared).await?,
                    Turn::Finished,
                );
                assert!(pending.is_none());
                assert_eq!(fs::read_to_string(&search_log)?.lines().count(), searches);
            }
            Ok::<_, anyhow::Error>(())
        };
        let deliver = async {
            let mut first_evidence = None;
            for (id, game) in [(1, "first-game"), (2, "second-game"), (3, "cache-miss-control")] {
                let (mut stream, _) = publication.accept().await?;
                assert!(matches!(wire::read::<Message>(&mut stream).await?, Message::NextShared));
                let work = Work {
                    kind: wire::FindingKind::Simple { id, cursor: 0, generation: 1 },
                    game: game.into(),
                    ply: 0,
                    token: game.into(),
                    fen: "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1".into(),
                    depth: 10,
                };
                wire::send(&mut stream, &serde_json::json!({
                    "status": "ok", "work": work, "root": "e2e4",
                })).await?;

                let (mut stream, _) = publication.accept().await?;
                let command = wire::read::<Message>(&mut stream).await?;
                let Message::Submit { work, evidence, followups } = command else {
                    anyhow::bail!("Expected qualification submit for {game}, got {command:?}");
                };
                assert_eq!(work.game, game);
                assert_eq!(evidence["lines"][0]["first_move"], "e2e4");
                assert_eq!(&evidence, first_evidence.get_or_insert_with(|| evidence.clone()));
                assert!(followups.is_empty());
                wire::send(&mut stream, &wire::SubmitReply::Ok {
                    outcome: wire::Verdict::Kept,
                }).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let serve_cache = async {
            let mut stored = None;
            let mut reads = 0;
            let mut writes = 0;
            // The third game sees the same address with the entry deliberately unavailable.
            for _ in 0..5 {
                let (mut stream, _) = cache.accept().await?;
                let reply = match wire::read::<Message>(&mut stream).await? {
                    Message::CacheGet { key, .. } => {
                        reads += 1;
                        if let Some((expected_key, frame)) = &stored {
                            assert_eq!(&key, expected_key);
                            if reads == 2 {
                                serde_json::json!({"frame": frame, "stored_at": null})
                            } else {
                                Value::Null
                            }
                        } else {
                            Value::Null
                        }
                    }
                    Message::CachePut { key, frame, .. } => {
                        writes += 1;
                        stored = Some((key, frame));
                        Value::Null
                    }
                    other => anyhow::bail!("Unexpected cache fixture request {other:?}"),
                };
                wire::send(&mut stream, &reply).await?;
            }
            assert_eq!((reads, writes), (3, 2));
            Ok::<_, anyhow::Error>(())
        };
        timeout(Duration::from_secs(8), async {
            tokio::try_join!(qualify, deliver, serve_cache)
        }).await??;
        Ok(())
    }

    #[tokio::test]
    async fn ready_qualification_lanes_alternate_and_replay_independently() -> Result<()> {
        async fn receive(socket: &UnixListener) -> Result<(UnixStream, Vec<u8>, Message)> {
            let (mut stream, _) = socket.accept().await?;
            let mut frame = Vec::new();
            wire::read_frame(&mut stream, &mut frame).await?;
            let request = serde_json::from_slice(&frame)?;
            Ok((stream, frame, request))
        }

        let path = std::env::temp_dir().join(format!("tempo-qualification-lanes-{}", std::process::id()));
        let socket = UnixListener::bind(&path)?;
        let engine = Stockfish::new("/nonexistent/stockfish".into());
        let admission = Semaphore::new(0);
        let evidence = serde_json::json!({"status":"evaluated","depth":10,"lines":[]});
        let work = |token: &str, kind| Work {
            game: token.into(),
            ply: 0,
            token: token.into(),
            fen: "root".into(),
            depth: 10,
            kind,
        };
        let legacy = work("predecessor", wire::FindingKind::Fork);
        let shared = |id| work(
            if id == 1 { "first" } else { "second" },
            wire::FindingKind::Simple { id, cursor: 0, generation: 1 },
        );
        let committed = wire::SubmitReply::Ok { outcome: wire::Verdict::Published };
        let deliver = async {
            for (offer, work) in [
                (Message::NextShared, shared(1)),
                (Message::NextRetained, legacy.clone()),
            ] {
                let (mut stream, _, command) = receive(&socket).await?;
                ensure!(
                    std::mem::discriminant(&command) == std::mem::discriminant(&offer),
                    "The ready qualification lanes did not alternate: expected {offer:?}, got {command:?}",
                );
                wire::send(&mut stream, &serde_json::json!({
                    "status": "ok", "work": work, "evidence": evidence,
                })).await?;
                let (mut stream, _, command) = receive(&socket).await?;
                assert!(matches!(command, Message::Submit { work: submitted, .. } if submitted.token == work.token));
                wire::send(&mut stream, &committed).await?;
            }

            let (mut stream, _, command) = receive(&socket).await?;
            assert!(matches!(command, Message::NextShared));
            wire::send(&mut stream, &serde_json::json!({
                "status": "ok", "work": shared(2), "evidence": evidence,
            })).await?;
            let (stream, shared_frame, command) = receive(&socket).await?;
            assert!(matches!(command, Message::Submit { work, .. } if work.token == "second"));
            drop(stream);

            let (mut stream, _, command) = receive(&socket).await?;
            assert!(matches!(command, Message::NextRetained));
            let later_legacy = Work { token: "second-retained".into(), ..legacy };
            wire::send(&mut stream, &serde_json::json!({
                "status": "ok", "work": later_legacy, "evidence": evidence,
            })).await?;
            let (mut stream, retained_frame, command) = receive(&socket).await?;
            assert!(matches!(command, Message::Submit { work, .. } if work.token == later_legacy.token));
            wire::send(&mut stream, &wire::SubmitReply::QueueDeferred).await?;

            let (mut stream, replay, _) = receive(&socket).await?;
            assert_eq!(replay, retained_frame);
            wire::send(&mut stream, &committed).await?;
            let (mut stream, _, command) = receive(&socket).await?;
            assert!(matches!(command, Message::NextRetained));
            wire::send(&mut stream, &serde_json::json!({"status": "ok", "work": null})).await?;

            let (mut stream, replay, _) = receive(&socket).await?;
            assert_eq!(replay, shared_frame);
            wire::send(&mut stream, &committed).await?;
            let (mut stream, _, command) = receive(&socket).await?;
            assert!(matches!(command, Message::NextShared));
            wire::send(&mut stream, &serde_json::json!({"status": "ok", "work": null})).await?;
            Ok::<_, anyhow::Error>(())
        };
        let result = timeout(Duration::from_secs(8), async {
            tokio::try_join!(run_publication(&path, &engine, &admission, true), deliver)
        }).await;
        fs::remove_file(path)?;
        result??;
        Ok(())
    }

    #[tokio::test]
    async fn qualification_drain_rechecks_an_expired_empty_offer() -> Result<()> {
        let path = std::env::temp_dir().join(format!("tempo-qualification-drain-{}", std::process::id()));
        let socket = UnixListener::bind(&path)?;
        let engine = Stockfish::new("/nonexistent/stockfish".into());
        let admission = Semaphore::new(0);
        let empty = serde_json::json!({"status": "ok", "work": null});
        let deliver = async {
            let (mut stream, _) = socket.accept().await?;
            assert!(matches!(wire::read::<Message>(&mut stream).await?, Message::NextShared));
            wire::send(&mut stream, &empty).await?;

            let (mut stream, _) = socket.accept().await?;
            assert!(matches!(wire::read::<Message>(&mut stream).await?, Message::NextRetained));
            let work = Work {
                game: "retained".into(),
                ply: 0,
                token: "retained".into(),
                fen: "root".into(),
                depth: 10,
                kind: wire::FindingKind::Fork,
            };
            wire::send(&mut stream, &serde_json::json!({
                "status": "ok", "work": work, "evidence": {"status":"evaluated"},
            })).await?;
            let (mut stream, _) = socket.accept().await?;
            assert!(matches!(wire::read::<Message>(&mut stream).await?, Message::Submit { .. }));
            sleep(Duration::from_secs(3)).await;
            wire::send(&mut stream, &wire::SubmitReply::Ok { outcome: wire::Verdict::Kept }).await?;

            let (mut stream, _) = socket.accept().await?;
            assert!(matches!(wire::read::<Message>(&mut stream).await?, Message::NextRetained));
            sleep(Duration::from_millis(2200)).await;
            wire::send(&mut stream, &empty).await?;

            let (mut stream, _) = socket.accept().await?;
            assert!(matches!(wire::read::<Message>(&mut stream).await?, Message::NextShared));
            wire::send(&mut stream, &empty).await?;
            Ok::<_, anyhow::Error>(())
        };
        let result = timeout(Duration::from_secs(9), async {
            tokio::try_join!(run_publication(&path, &engine, &admission, true), deliver)
        }).await;
        fs::remove_file(path)?;
        result??;
        Ok(())
    }

    #[tokio::test]
    async fn retained_scores_submit_with_no_available_engine_permit() -> Result<()> {
        let path =
            std::env::temp_dir().join(format!("tempo-retained-score-{}", std::process::id()));
        let socket = UnixListener::bind(&path)?;
        let engine = Stockfish::new("/nonexistent/stockfish".into());
        let admission = Semaphore::new(0);
        let mut pending = None;
        let evidence =
            serde_json::json!({"status":"evaluated","depth":10,"lines":[],"engine":"stored"});
        let deliver = async {
            let (mut intake, _) = socket.accept().await?;
            assert!(matches!(
                wire::read::<Message>(&mut intake).await?,
                Message::NextRetained
            ));
            wire::send(
                &mut intake,
                &serde_json::json!({
                    "status":"ok",
                    "work":{"game":"game","ply":0,"token":"recheck","fen":"root","depth":10},
                    "evidence":evidence,
                }),
            )
            .await?;
            let (mut writer, _) = socket.accept().await?;
            let Message::Submit {
                work,
                evidence: submitted,
                followups,
            } = wire::read::<Message>(&mut writer).await?
            else {
                anyhow::bail!("Expected a retained Submit")
            };
            assert_eq!(work.token, "recheck");
            assert_eq!(submitted, evidence);
            assert!(followups.is_empty());
            wire::send(
                &mut writer,
                &wire::SubmitReply::Ok {
                    outcome: wire::Verdict::Revised,
                },
            )
            .await?;
            Ok::<_, anyhow::Error>(())
        };
        let (handled, delivered) = timeout_at(Instant::now() + Duration::from_secs(5), async {
            tokio::join!(turn(&path, &engine, &admission, &mut pending, Message::NextRetained), deliver)
        })
        .await?;
        delivered?;
        assert_eq!(handled?, Turn::Finished);
        assert!(pending.is_none());
        fs::remove_file(path)?;
        Ok(())
    }

    #[tokio::test]
    async fn busy_or_lost_submit_replays_the_exact_frame_without_searching() -> Result<()> {
        let path = std::env::temp_dir().join(format!("tempo-replay-{}", std::process::id()));
        let socket = UnixListener::bind(&path)?;
        let engine = Stockfish::new("/nonexistent/stockfish".into());
        let admission = Semaphore::new(0);
        let mut pending = Some(Message::Submit {
            work: Work {
                kind: wire::FindingKind::Fork,
                game: "game".into(),
                ply: 0,
                token: "versioned".into(),
                fen: "root".into(),
                depth: 10,
            },
            evidence: serde_json::json!({"first": 1}),
            followups: vec![wire::ScoredPosition {
                fen: "follow-up".into(),
                evidence: serde_json::json!({"second":2}),
            }],
        });
        let original = serde_json::to_vec(pending.as_ref().unwrap())?;
        for (value, outcome) in [
            (
                Some(serde_json::json!({"status":"unavailable"})),
                Turn::Replay,
            ),
            (None, Turn::Replay),
            (
                Some(serde_json::json!({"status":"queue_deferred"})),
                Turn::QueueDeferred,
            ),
            (
                Some(serde_json::json!({"status":"ok", "outcome":"published"})),
                Turn::Finished,
            ),
        ] {
            let complete = outcome == Turn::Finished;
            let deliver = async {
                let (mut stream, _) = socket.accept().await?;
                let mut frame = Vec::new();
                wire::read_frame(&mut stream, &mut frame).await?;
                assert_eq!(frame, original);
                if let Some(value) = value {
                    wire::send(&mut stream, &value).await?;
                }
                Ok::<_, anyhow::Error>(())
            };
            let (handled, delivered) =
                tokio::join!(turn(&path, &engine, &admission, &mut pending, Message::NextRetained), deliver);
            delivered?;
            assert_eq!(handled?, outcome);
            assert_eq!(pending.is_none(), complete);
        }
        fs::remove_file(path)?;
        Ok(())
    }

    #[tokio::test]
    async fn definite_submit_failures_advance_through_addressed_retry() -> Result<()> {
        let path =
            std::env::temp_dir().join(format!("tempo-definite-retry-{}", std::process::id()));
        let socket = UnixListener::bind(&path)?;
        let engine = Stockfish::new("/nonexistent/stockfish".into());
        let admission = Semaphore::new(0);
        for error in [Failure::Protocol, Failure::InvalidRequest] {
            let oversized = matches!(error, Failure::InvalidRequest);
            let work = Work {
                kind: wire::FindingKind::Fork,
                game: "first".into(),
                ply: 0,
                token: "first-version".into(),
                fen: "first-root".into(),
                depth: 10,
            };
            let mut pending = Some(Message::Submit {
                work: work.clone(),
                evidence: if oversized {
                    Value::String("x".repeat(64 * 1024))
                } else {
                    serde_json::json!({"first": 1})
                },
                followups: vec![],
            });
            let deliver = async {
                if !oversized {
                    let (mut stream, _) = socket.accept().await?;
                    let request = wire::read::<Message>(&mut stream).await?;
                    assert!(
                        matches!(request, Message::Submit { work: first, .. } if first.token == work.token)
                    );
                    wire::send(&mut stream, &wire::SubmitReply::Retry { error }).await?;
                }
                let (mut stream, _) = socket.accept().await?;
                let request = wire::read::<Message>(&mut stream).await?;
                assert!(matches!(
                    request, Message::Retry { work: first, error: cause }
                    if first.token == work.token && std::mem::discriminant(&cause) == std::mem::discriminant(&error)
                ));
                wire::send(&mut stream, &serde_json::json!({"status":"ok"})).await?;
                Ok::<_, anyhow::Error>(())
            };
            let (handled, delivered) =
                tokio::join!(turn(&path, &engine, &admission, &mut pending, Message::NextRetained), deliver);
            delivered?;
            assert_eq!(handled?, Turn::Finished);
            assert!(pending.is_none());

            let next = async {
                let (mut stream, _) = socket.accept().await?;
                assert!(matches!(
                    wire::read::<Message>(&mut stream).await?,
                    Message::NextRetained
                ));
                let second = Work {
                    ply: 1,
                    token: "second-version".into(),
                    ..work
                };
                wire::send(
                    &mut stream,
                    &serde_json::json!({"status":"ok","work":second}),
                )
                .await?;
                Ok::<_, anyhow::Error>(())
            };
            let (handled, delivered) =
                tokio::join!(turn(&path, &engine, &admission, &mut pending, Message::NextRetained), next);
            delivered?;
            assert_eq!(handled?, Turn::Idle);
        }
        fs::remove_file(path)?;
        Ok(())
    }

    #[tokio::test]
    async fn lesson_lines_only_use_background_capacity() -> Result<()> {
        use tokio::io::AsyncWriteExt;
        let (scratch, executable) = watch_fixture("ll")?;
        let database = watch_database(&scratch)?;
        let cache = UnixListener::bind(wire::stockfish_cache_path(&database))?;
        let admission = Semaphore::new(1);
        let request = wire::EngineRequest {
            fen: "rnbq1r2/1ppp2kp/3n4/3B4/pP6/N1PpB3/P6P/R3K1R1 b Q - 0 1".into(),
            mode: wire::EngineMode::LessonLines { remaining_ms: 3000 },
        };
        assert!(!EngineService::Impact.accepts(&request.mode));
        assert!(!EngineService::Analysis.accepts(&request.mode));
        assert!(!EngineService::Verification.accepts(&request.mode));
        assert!(!EngineService::Review.accepts(&request.mode));
        let run = async {
            for _ in 0..2 {
                // Recreate the engine so its in-memory recent results cannot satisfy the retry.
                let engine = managed_engine(executable.clone(), &database);
                let (mut client, server) = tokio::io::duplex(4096);
                client.write_all(&serde_json::to_vec(&request)?).await?;
                client.write_all(b"\n").await?;
                serve_engine(server, &engine, &admission, EngineService::Lesson, Instant::now()).await?;
                let lines: Vec<Vec<String>> = wire::read(&mut client).await?;
                assert_eq!(lines, [["d8g5"], ["g7f6"]]);
                assert_eq!(admission.available_permits(), 1);
            }
            Ok::<_, anyhow::Error>(())
        };
        let serve_cache = async {
            let entry = scratch.0.join("entry");
            let mut address = None;
            for step in 0..3 {
                let (mut stream, _) = cache.accept().await?;
                let reply = match (step, wire::read::<Message>(&mut stream).await?) {
                    (0, Message::CacheGet { key, .. }) => {
                        address = Some(key);
                        Value::Null
                    }
                    (1, Message::CachePut { key, frame, .. }) => {
                        assert_eq!(Some(key), address);
                        assert_eq!(frame["depth"], 14);
                        assert_eq!(frame["lines"].as_array().unwrap().len(), 2);
                        fs::write(&entry, serde_json::to_vec(&frame)?)?;
                        Value::Null
                    }
                    (2, Message::CacheGet { key, .. }) => {
                        assert_eq!(Some(key), address);
                        let frame: Value = serde_json::from_slice(&fs::read(&entry)?)?;
                        serde_json::json!({"frame": frame, "stored_at": null})
                    }
                    other => anyhow::bail!("Unexpected lesson cache request {other:?}"),
                };
                wire::send(&mut stream, &reply).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        timeout(Duration::from_secs(7), async { tokio::try_join!(run, serve_cache) }).await??;
        assert_eq!(fs::read(scratch.0.join("search-count"))?, b"x");
        Ok(())
    }

    #[tokio::test]
    async fn comparison_worker_obeys_remaining_budget() -> Result<()> {
        use tokio::io::AsyncWriteExt;
        let (scratch, executable) = watch_fixture("compare-budget")?;
        let engine = Stockfish::new(executable);
        let admission = Semaphore::new(1);
        let (mut client, server) = UnixStream::pair()?;
        let request = serde_json::json!({
            "fen": "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1",
            "mode": {"compare_replies":{"moves":["e2e4","d2d4"],"remaining_ms":600}}
        });
        client.write_all(format!("{request}\n").as_bytes()).await?;
        // Keep the client connected. The worker must stop its own stalled search.
        timeout(Duration::from_millis(1500), serve_engine(
            server, &engine, &admission, EngineService::Analysis, Instant::now(),
        )).await.context("comparison restarted the worker budget")??;
        assert!(scratch.0.join("search-started").exists());
        assert_eq!(admission.available_permits(), 1);
        let response: Value = wire::read(&mut client).await?;
        assert_eq!(response["status"], "unavailable");
        Ok(())
    }

    async fn request_quick(
        engine: &Stockfish,
        admission: &Semaphore,
        fen: &str,
    ) -> wire::QuickRootsReply {
        use tokio::io::AsyncWriteExt;
        let accepted_at = Instant::now();
        let (mut client, server) = UnixStream::pair().unwrap();
        let request = wire::EngineRequest {
            fen: fen.into(),
            mode: wire::EngineMode::QuickRoots {
                remaining_ms: wire::QUICK_MAX_MILLIS,
            },
        };
        let mut frame = serde_json::to_vec(&request).unwrap();
        frame.push(b'\n');
        let (serving, reply) = tokio::join!(
            serve_engine(server, engine, admission, EngineService::Verification, accepted_at),
            async {
                // Leave the writer open as the real forwarding client does.
                client.write_all(&frame).await.unwrap();
                wire::read(&mut client).await.unwrap()
            }
        );
        serving.unwrap();
        reply
    }

    struct ShortWriter {
        bytes: Vec<u8>,
        blocked: bool,
        stay_blocked: bool,
        shutdown: bool,
    }

    impl AsyncWrite for ShortWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            bytes: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            use std::task::Poll::*;
            if self.stay_blocked && !self.bytes.is_empty() {
                return Pending;
            }
            self.blocked = !self.blocked;
            if self.blocked {
                cx.waker().wake_by_ref();
                return Pending;
            }
            let count = bytes.len().min(3);
            self.bytes.extend_from_slice(&bytes[..count]);
            Ready(Ok(count))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            self.shutdown = true;
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn busy_reply_retries_short_writes_and_would_block() {
        let mut stream = ShortWriter {
            bytes: Vec::new(),
            blocked: false,
            stay_blocked: false,
            shutdown: false,
        };
        reject_busy(&mut stream, Instant::now()).await.unwrap();
        assert!(stream.shutdown);
        assert!(matches!(
            serde_json::from_slice(&stream.bytes).unwrap(),
            wire::QuickRootPairReply::Failure(wire::QuickRootsReply::Busy {})
        ));
        assert!(matches!(
            serde_json::from_slice(&stream.bytes).unwrap(),
            wire::ReplyComparison::Busy
        ));
        assert!(matches!(
            serde_json::from_slice(&stream.bytes).unwrap(),
            wire::EngineReply::Busy
        ));
    }

    #[tokio::test]
    async fn busy_reply_bounds_stall_and_can_be_cancelled() {
        let mut stream = ShortWriter {
            bytes: Vec::new(),
            blocked: false,
            stay_blocked: true,
            shutdown: false,
        };
        let error = reject_busy(&mut stream, Instant::now()).await.unwrap_err();
        assert!(error.is::<tokio::time::error::Elapsed>());
        assert_eq!(stream.bytes.len(), 3);
        assert!(!stream.shutdown);

        // Dropping the accept loop during rejection drops its inline writer.
        stream.bytes.clear();
        stream.blocked = true;
        let mut pending = Box::pin(reject_busy(&mut stream, Instant::now()));
        tokio::select! {
            biased;
            result = &mut pending => panic!("stalled rejection completed: {result:?}"),
            _ = tokio::task::yield_now() => {}
        }
        drop(pending);
        assert_eq!(stream.bytes.len(), 3);
        assert!(!stream.shutdown);
    }

    #[tokio::test]
    async fn discovery_holds_no_physical_engine_permit() {
        let socket = std::env::temp_dir().join(format!("tempo-discovery-{}", std::process::id()));
        let listener = UnixListener::bind(&socket).unwrap();
        let admission = Semaphore::new(1);
        let engine = Stockfish::new("/nonexistent/stockfish".into());
        let mut pending = None;
        let (work, observed) =
            tokio::join!(turn(&socket, &engine, &admission, &mut pending, Message::NextRetained), async {
                let (mut stream, _) = listener.accept().await.unwrap();
                assert!(matches!(
                    wire::read(&mut stream).await.unwrap(),
                    Message::NextRetained
                ));
                let permits = admission.available_permits();
                wire::send(&mut stream, &serde_json::json!({"status":"ok","work":null}))
                    .await
                    .unwrap();
                permits
            });
        assert_eq!(work.unwrap(), Turn::Idle);
        assert_eq!(observed, 1);
        fs::remove_file(socket).unwrap();
    }

    #[tokio::test]
    async fn saturated_listener_rejects_and_recovers_after_disconnect() {
        use tokio::io::AsyncWriteExt;
        let socket = std::env::temp_dir().join(format!("tempo-busy-{}", std::process::id()));
        let listener = UnixListener::bind(&socket).unwrap();
        let admission = std::sync::Arc::new(Semaphore::new(1));
        let connections = std::sync::Arc::new(Semaphore::new(2));
        let running = admission.try_acquire().unwrap();
        let occupied = connections.try_acquire_many(2).unwrap();
        let task = tokio::spawn(accept_engine(
            listener,
            Stockfish::new("/nonexistent/stockfish".into()),
            admission.clone(),
            connections.clone(),
            EngineService::Analysis,
        ));

        drop(UnixStream::connect(&socket).await.unwrap());
        let mut client = UnixStream::connect(&socket).await.unwrap();
        let reply = timeout(ENGINE_HANDSHAKE, wire::read(&mut client))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(reply, wire::EngineReply::Busy));
        assert_eq!(admission.available_permits(), 0);
        drop(occupied);

        // A parsed request still uses the same physical engine admission.
        let request = wire::EngineRequest {
            fen: "6k1/6P1/7p/8/5K2/3Q3P/1rp4n/8 b - - 0 1".into(),
            mode: wire::EngineMode::QuickRoots {
                remaining_ms: wire::QUICK_MAX_MILLIS,
            },
        };
        let mut frame = serde_json::to_vec(&request).unwrap();
        frame.push(b'\n');
        let mut client = UnixStream::connect(&socket).await.unwrap();
        client.write_all(&frame).await.unwrap();
        let reply: wire::QuickRootsReply = timeout(ENGINE_HANDSHAKE, wire::read(&mut client))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(reply, wire::QuickRootsReply::Busy {}));
        drop(running);

        let mut client = UnixStream::connect(&socket).await.unwrap();
        client.write_all(&frame).await.unwrap();
        let reply: wire::QuickRootsReply = timeout(Duration::from_secs(2), wire::read(&mut client))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(reply, wire::QuickRootsReply::Unavailable {}));
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        fs::remove_file(socket).unwrap();
    }

    #[tokio::test]
    async fn quick_request_respects_its_worker_admission() {
        let engine = Stockfish::new("/nonexistent/stockfish".into());
        let admission = Semaphore::new(1);
        let fen = "6k1/6P1/7p/8/5K2/3Q3P/1rp4n/8 b - - 0 1";
        let hold = admission.try_acquire().unwrap();
        assert!(matches!(
            request_quick(&engine, &admission, fen).await,
            wire::QuickRootsReply::Busy {}
        ));
        drop(hold);
        assert!(matches!(
            request_quick(&engine, &admission, fen).await,
            wire::QuickRootsReply::Unavailable {}
        ));
    }

    struct WatchScratch(PathBuf);
    impl Drop for WatchScratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    async fn wait_for_search(started: &Path) -> Result<()> {
        timeout(Duration::from_secs(2), async {
            while !started.exists() {
                sleep(Duration::from_millis(5)).await;
            }
        }).await.context("held search never entered the subprocess")
    }

    fn watch_fixture(name: &str) -> Result<(WatchScratch,PathBuf)> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let scratch = std::env::temp_dir().join(format!("tempo-{name}-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&scratch)?;
        let scratch = WatchScratch(scratch);
        let executable = scratch.0.join("stockfish");
        fs::write(
            &executable,
            r#"#!/bin/sh
printf 'id name Stockfish watch fixture\nuciok\n'
while IFS= read -r line; do
    case "$line" in
        isready) printf 'readyok\n' ;;
        'setoption name MultiPV value 2') two=1 ;;
        'position fen rnbqkbnr/'*) stall=1 ;;
        go*)
            if [ "$stall" = 1 ]; then
                : > "${0%/*}/search-started"
                exec /bin/sleep 30
            fi
            printf x >> "${0%/*}/search-count"
            set -- $line
            depths="$3"
            if [ "$3" = 20 ]; then depths="8 10 12 14 16 18 20"; fi
            for depth in $depths; do
                printf 'info depth %s multipv 1 score cp 20 pv d8g5\n' "$depth"
                printf 'info depth %s multipv 2 score cp 15 pv g7f6\n' "$depth"
                [ "$two" = 1 ] || printf 'info depth %s multipv 3 score cp 9 pv g7h8\n' "$depth"
            done
            printf 'bestmove d8g5\n'
            ;;
    esac
done
"#,
        )?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;

        Ok((scratch,executable))
    }

    async fn send_engine(path: &Path, request: &wire::EngineRequest) -> Result<UnixStream> {
        use tokio::io::AsyncWriteExt;
        let mut client = UnixStream::connect(path).await?;
        let mut frame = serde_json::to_vec(request)?;
        frame.push(b'\n');
        client.write_all(&frame).await?;
        Ok(client)
    }

    fn watch_database(scratch: &WatchScratch) -> Result<PathBuf> {
        use std::os::unix::fs::DirBuilderExt;
        let database = scratch.0.join("db");
        fs::write(&database, [])?;
        fs::DirBuilder::new().mode(0o700).create(database.with_extension("tq"))?;
        Ok(database)
    }

    #[tokio::test]
    async fn stalled_lesson_does_not_block_exchange_search() -> Result<()> {
        use tokio::io::AsyncWriteExt;
        use wire::{EngineMode, EngineRequest, SparRootsReply};
        let (scratch, executable) = watch_fixture("lx")?;
        let database = watch_database(&scratch)?;
        start_watch_engines(&database, &Stockfish::new(executable));
        let lesson = EngineRequest {
            fen: "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1".into(),
            mode: EngineMode::LessonLines { remaining_ms: 5000 },
        };
        let mut held = send_engine(&wire::lesson_path(&database), &lesson).await?;
        wait_for_search(&scratch.0.join("search-started")).await?;
        let fen = "rnbq1r2/1ppp2kp/3n4/3B4/pP6/N1PpB3/P6P/R3K1R1 b Q - 0 1";
        for depth in [16, 18] {
            let exchange = EngineRequest {
                fen: fen.into(),
                mode: EngineMode::HistoryRoots {
                    history: wire::PositionHistory { start: fen.into(), moves: vec![] },
                    remaining_ms: wire::CONFIRM_MILLIS, depth,
                },
            };
            assert!(!EngineService::Lesson.accepts(&exchange.mode));
            let mut peer = send_engine(&wire::impact_path(&database), &exchange).await?;
            let result = timeout(Duration::from_secs(2), wire::read::<SparRootsReply>(&mut peer)).await??;
            assert!(matches!(result, SparRootsReply::Evaluated { depth: actual, lines, .. }
                if actual == depth && lines.len() == 3), "exchange search was unavailable");
            assert!(matches!(held.try_read(&mut [0; 1]), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
        }
        held.shutdown().await?;
        let mut bytes = Vec::new();
        timeout(Duration::from_secs(2), held.read_to_end(&mut bytes)).await??;
        Ok(())
    }

    #[tokio::test]
    async fn impact_slot_is_independent_of_game_review() -> Result<()> {
        use tokio::io::AsyncWriteExt;
        use wire::{EngineMode, EngineRequest};
        let (scratch, executable) = watch_fixture("impact")?;
        let database = watch_database(&scratch)?;
        let engine = Stockfish::new(executable);
        start_watch_engines(&database, &engine);
        let search = |fen: &str, depth| EngineRequest {
            fen: fen.into(),
            mode: EngineMode::HistoryRoots {
                history: wire::PositionHistory { start: fen.into(), moves: vec![] },
                remaining_ms: wire::PREVIEW_MILLIS, depth,
            },
        };
        let start = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
        let position = "rnbq1r2/1ppp2kp/3n4/3B4/pP6/N1PpB3/P6P/R3K1R1 b Q - 0 1";
        assert!(!EngineService::Impact.accepts(&search(start, 20).mode));
        assert!(!EngineService::Impact.accepts(&EngineMode::MoveAnalysisRoots));
        let path = wire::impact_path(&database);
        let mut held = send_engine(&path, &search(start, 12)).await?;
        wait_for_search(&scratch.0.join("search-started")).await?;
        let mut other = send_engine(&path, &search(position, 12)).await?;
        let busy = timeout(Duration::from_secs(1), wire::read::<Value>(&mut other)).await??;
        assert_eq!(busy["status"], "busy");
        let mut review = send_engine(&wire::review_path(&database), &search(position, 12)).await?;
        let result = timeout(Duration::from_secs(2), wire::read::<Value>(&mut review)).await??;
        assert_eq!(result["depth"], 12, "impact blocked review: {result}");
        assert!(matches!(held.try_read(&mut [0;1]), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
        held.shutdown().await?;
        let _ = timeout(Duration::from_secs(2), wire::read::<Value>(&mut held)).await??;
        let mut resumed = send_engine(&path, &search(position, 12)).await?;
        let result = timeout(Duration::from_secs(2), wire::read::<Value>(&mut resumed)).await??;
        assert_eq!(result["depth"], 12, "cleanup leaked impact slot: {result}");
        for depth in [16, 18] {
            assert!(!EngineService::Review.accepts(&search(position, depth).mode));
            let mut peer = send_engine(&path, &search(position, depth)).await?;
            let result = timeout(Duration::from_secs(2), wire::read::<Value>(&mut peer)).await??;
            assert_eq!(result["depth"], depth, "exchange search: {result}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn review_slot_is_independent_of_live_analysis() -> Result<()> {
        use tokio::io::AsyncWriteExt;
        use wire::{EngineMode, EngineRequest};
        let (scratch, executable) = watch_fixture("review")?;
        let database = watch_database(&scratch)?;
        let engine = Stockfish::new(executable);
        start_watch_engines(&database, &engine);
        let start = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
        let review = EngineRequest {
            fen: start.into(),
            mode: EngineMode::HistoryRoots {
                history: wire::PositionHistory { start: start.into(), moves: vec![] },
                remaining_ms: wire::PREVIEW_MILLIS, depth: 12,
            },
        };
        let live = EngineRequest {
            fen: "rnbq1r2/1ppp2kp/3n4/3B4/pP6/N1PpB3/P6P/R3K1R1 b Q - 0 1".into(),
            mode: EngineMode::MoveAnalysisRoots,
        };
        assert!(!EngineService::Review.accepts(&live.mode));
        assert!(!EngineService::Analysis.accepts(&review.mode));
        assert!(!EngineService::Verification.accepts(&review.mode));
        let path = wire::review_path(&database);
        let mut held = send_engine(&path, &review).await?;
        wait_for_search(&scratch.0.join("search-started")).await?;
        let mut other = send_engine(&path, &review).await?;
        let busy = timeout(Duration::from_secs(1), wire::read::<Value>(&mut other)).await??;
        assert_eq!(busy["status"], "busy");
        let client = send_engine(&wire::engine_path(&database), &live).await?;
        let mut reader = BufReader::new(client);
        let mut bytes = String::new();
        timeout(Duration::from_secs(2), reader.read_to_string(&mut bytes)).await??;
        let result: Value = serde_json::from_str(bytes.lines().last().context("no result")?)?;
        assert_eq!(result["depth"], 20, "review blocked live analysis: {result}");
        assert!(matches!(held.try_read(&mut [0;1]), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
        held.shutdown().await?;
        let _ = timeout(Duration::from_secs(2), wire::read::<Value>(&mut held)).await??;
        let mut resumed = send_engine(&path, &EngineRequest {
            fen: live.fen.clone(),
            mode: EngineMode::HistoryRoots {
                history: wire::PositionHistory {start:live.fen, moves:vec![]},
                remaining_ms: wire::PREVIEW_MILLIS, depth: 12,
            },
        }).await?;
        let result = timeout(Duration::from_secs(2), wire::read::<Value>(&mut resumed)).await??;
        assert_eq!(result["depth"], 12, "cleanup leaked review slot: {result}");
        Ok(())
    }

    #[tokio::test]
    async fn watch_slots_keep_analysis_and_verification_independent() -> Result<()> {
        use tokio::io::AsyncWriteExt;
        use wire::{EngineMode, EngineRequest};

        async fn exchange(
            engine: &Stockfish,
            admission: &Semaphore,
            service: EngineService,
            request: EngineRequest,
        ) -> Result<Value> {
            let deep = matches!(request.mode, EngineMode::MoveAnalysisRoots);
            let (mut client, server) = tokio::io::duplex(wire::ENGINE_REQUEST_BYTES);
            let (served, reply) = tokio::join!(
                serve_engine(server, engine, admission, service, Instant::now()),
                async {
                    let mut frame = serde_json::to_vec(&request)?;
                    frame.push(b'\n');
                    client.write_all(&frame).await?;
                    if deep {
                        let mut reader = BufReader::new(&mut client);
                        let mut frames = Vec::<Value>::new();
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).await? == 0 { break; }
                            frames.push(serde_json::from_str(&line)?);
                        }
                        if frames.last().is_some_and(|reply| reply["status"] == "evaluated") {
                            assert_eq!(frames.iter().map(|frame| frame["depth"].as_u64().unwrap()).collect::<Vec<_>>(),
                                vec![8, 10, 12, 14, 16, 18, 20]);
                        }
                        Ok::<_, std::io::Error>(frames.pop().unwrap())
                    } else {
                        wire::read::<Value>(&mut client).await
                    }
                },
            );
            served?;
            Ok(reply?)
        }

        let (scratch, executable) = watch_fixture("watch-slots")?;
        let (background, background_admission) = engine_slot(executable.clone());
        let (analysis, analysis_admission) = engine_slot(executable.clone());
        let (verification, verification_admission) = engine_slot(executable);
        let background_permit = background_admission.clone().try_acquire_owned()?;
        let start = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
        let (stop, cancelled) = tokio::sync::oneshot::channel();
        let running_background = tokio::spawn(async move {
            let _permit = background_permit;
            background.analyze_until(
                Request { fen: start.into(), options: Options::default() },
                async { let _ = cancelled.await; },
            ).await
        });
        let started = scratch.0.join("search-started");
        wait_for_search(&started).await?;

        let solver = "rnbq1r2/1ppp2kp/3n4/3B4/pP6/N1PpB3/P6P/R3K1R1 b Q - 0 1";
        let scored = || EngineRequest { fen: solver.into(), mode: EngineMode::MoveAnalysisRoots };
        let reply = exchange(&analysis, &analysis_admission, EngineService::Analysis, scored()).await?;
        assert_eq!(reply["status"], "evaluated", "background work blocked analysis: {reply}");
        assert_eq!(reply["depth"], 20);
        let legacy = exchange(&analysis, &analysis_admission, EngineService::Analysis,
            EngineRequest { fen: solver.into(), mode: EngineMode::LineReviewRoots }).await?;
        assert_eq!(legacy["status"], "evaluated");
        assert_eq!(legacy["depth"], 8);
        assert_eq!(reply["lines"].as_array().unwrap().len(), 3);
        assert_eq!(reply["lines"][0]["first_move"], "d8g5");
        assert!(!running_background.is_finished());

        // Holding foreground work still bounds that slot, without blocking verification.
        fs::remove_file(&started)?;
        let (mut held_client, server) = tokio::io::duplex(wire::ENGINE_REQUEST_BYTES);
        let held_engine = analysis.clone();
        let held_admission = analysis_admission.clone();
        let running_analysis = tokio::spawn(async move {
            serve_engine(server, &held_engine, &held_admission, EngineService::Analysis, Instant::now()).await
        });
        let mut held_frame = serde_json::to_vec(&EngineRequest {
            fen: start.into(), mode: EngineMode::MoveAnalysisRoots,
        })?;
        held_frame.push(b'\n');
        held_client.write_all(&held_frame).await?;
        wait_for_search(&started).await?;
        let busy = exchange(&analysis, &analysis_admission, EngineService::Analysis, scored()).await?;
        assert_eq!(busy["status"], "busy");

        let verified = exchange(&verification, &verification_admission, EngineService::Verification,
            EngineRequest { fen: solver.into(), mode: EngineMode::QuickRootPair {
                second_fen: solver.replace(" 0 1", " 1 2"), remaining_ms: wire::QUICK_MAX_MILLIS,
            } },
        ).await?;
        let wire::QuickRootPairReply::Compared { frames } = serde_json::from_value(verified.clone())? else {
            anyhow::bail!("analysis blocked verification: {verified}");
        };
        for frame in frames {
            let wire::QuickRootsReply::Evaluated { depth, lines, .. } = frame else {
                anyhow::bail!("missing exact verification frame");
            };
            assert_eq!(depth, wire::QUICK_MAX_DEPTH);
            assert_eq!(lines.len(), 3);
            assert_eq!(lines[0].first_move, "d8g5");
        }
        assert!(!running_background.is_finished());
        assert!(!running_analysis.is_finished());

        // A half-close cancels the held engine but keeps its cleanup acknowledgement readable.
        held_client.shutdown().await?;
        let mut acknowledgement = Vec::new();
        timeout(Duration::from_secs(2), held_client.read_to_end(&mut acknowledgement)).await??;
        let cancelled: Value = serde_json::from_slice(&acknowledgement)?;
        assert_eq!(cancelled["status"], "unavailable");
        assert_eq!(analysis_admission.available_permits(), 1);
        let explicit = exchange(&analysis, &analysis_admission, EngineService::Analysis,
            EngineRequest { fen: solver.into(), mode: EngineMode::LineReviewRoots }).await?;
        assert_eq!(explicit["depth"], 8);
        timeout(Duration::from_secs(2), running_analysis).await???;
        fs::remove_file(&started)?;
        let (mut report_client, server) = tokio::io::duplex(wire::ENGINE_REQUEST_BYTES);
        let report_engine = analysis.clone();
        let report_slot = analysis_admission.clone();
        let report = tokio::spawn(async move {
            serve_engine(server, &report_engine, &report_slot, EngineService::Analysis, Instant::now()).await
        });
        let mut frame = serde_json::to_vec(&EngineRequest {
            fen: start.into(),
            mode: EngineMode::SparRoots {
                history: wire::PositionHistory { start: start.into(), moves: vec![] },
                root: Some("e2e4".into()), remaining_ms: 5000,
            },
        })?;
        frame.push(b'\n');
        report_client.write_all(&frame).await?;
        wait_for_search(&started).await?;
        assert_eq!(analysis_admission.available_permits(), 0);
        report_client.shutdown().await?;
        let ack = timeout(Duration::from_secs(2), wire::read::<Value>(&mut report_client)).await??;
        assert_eq!(ack["status"], "unavailable");
        assert_eq!(analysis_admission.available_permits(), 1);
        let recovered = exchange(&analysis, &analysis_admission, EngineService::Analysis, scored()).await?;
        assert_eq!(recovered["depth"], 20);
        report.await??;
        let _ = stop.send(());
        assert_eq!(timeout(Duration::from_secs(2), running_background).await??, Err(Error::Cancelled));
        assert_eq!(background_admission.available_permits(), 1);
        assert_eq!(analysis_admission.available_permits(), 1);
        assert_eq!(verification_admission.available_permits(), 1);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "needs a host-provisioned Stockfish 19 binary"]
    async fn native_review_and_live_analysis_overlap() -> Result<()> {
        use wire::{EngineMode, EngineRequest};
        let engine = Stockfish::new(std::env::var_os("TEMPO_TEST_STOCKFISH")
            .context("set TEMPO_TEST_STOCKFISH")?.into());
        let (scratch, _) = watch_fixture("native")?;
        let database = watch_database(&scratch)?;
        start_watch_engines(&database, &engine);
        let start = "1r4k1/5pp1/7p/8/8/7P/5PP1/1R4K1 w - - 1 2";
        let mut review = send_engine(&wire::review_path(&database), &EngineRequest {
            fen: start.into(),
            mode: EngineMode::HistoryRoots {
                history: wire::PositionHistory { start:start.into(), moves:vec![] },
                remaining_ms: wire::CONFIRM_MILLIS, depth: 20,
            },
        }).await?;
        let live = send_engine(&wire::engine_path(&database), &EngineRequest {
            fen: "rnbq1r2/1ppp2kp/3n4/3B4/pP6/N1PpB3/P6P/R3K1R1 b Q - 0 1".into(),
            mode: EngineMode::MoveAnalysisRoots,
        }).await?;
        let mut client = BufReader::new(live);
        let mut bytes = String::new();
        timeout(Duration::from_secs(wire::MOVE_ANALYSIS_SECONDS), client.read_to_string(&mut bytes)).await??;
        let result: Value = serde_json::from_str(bytes.lines().last().context("no live result")?)?;
        assert_eq!(result["depth"], 20, "live analysis: {result}");
        assert!(matches!(review.try_read(&mut [0;1]), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
        let result = timeout(Duration::from_secs(60), wire::read::<Value>(&mut review)).await??;
        assert_eq!(result["depth"], 20, "review: {result}");
        Ok(())
    }

    #[tokio::test]
    #[ignore = "needs a host-provisioned Stockfish 19 binary"]
    async fn native_pasted_history_depths() -> Result<()> {
        use tokio::io::AsyncWriteExt;
        let path = std::env::var_os("TEMPO_TEST_STOCKFISH").context("set TEMPO_TEST_STOCKFISH")?;
        let engine = Stockfish::new(path.into());
        let admission = Semaphore::new(1);
        for depth in [12, 20] {
            let (mut client, server) = UnixStream::pair()?;
            let body = wire::EngineRequest {
                fen: "1r4k1/5pp1/7p/8/8/7P/5PP1/1R4K1 w - - 1 2".into(),
                mode: wire::EngineMode::HistoryRoots {
                    history: wire::PositionHistory {
                        start: "r5k1/5pp1/7p/8/8/7P/5PP1/1R4K1 b - - 0 1".into(),
                        moves: vec!["a8b8".into()],
                    },
                    remaining_ms: if depth == 12 { wire::PREVIEW_MILLIS } else { wire::CONFIRM_MILLIS },
                    depth,
                },
            };
            let mut frame = serde_json::to_vec(&body)?;
            frame.push(b'\n');
            let (served, reply) = tokio::join!(
                serve_engine(server, &engine, &admission, EngineService::Review, Instant::now()),
                async {
                    client.write_all(&frame).await?;
                    wire::read::<wire::SparRootsReply>(&mut client).await
                }
            );
            served?;
            let wire::SparRootsReply::Evaluated { depth: actual, lines, .. } = reply? else {
                anyhow::bail!("No complete history frame at depth {depth}");
            };
            assert_eq!(actual, depth);
            let cp = |movement: &str| match lines.iter().find(|line| line.first_move == movement).unwrap().score {
                wire::Score::Centipawns { white } => white,
                other => panic!("expected a finite score for {movement}, got {other:?}"),
            };
            let best = cp("b1b8");
            let played = cp("g2g3");
            assert!(best - played >= 100);
            eprintln!("depth {depth}, {} roots, Rxb8+ {best}, g3 {played}", lines.len());
            assert_eq!(admission.available_permits(), 1);
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "needs a host-provisioned Stockfish 19 binary"]
    async fn native_spar_review_all_roots_and_restricted_comparison() -> Result<()> {
        use tokio::io::AsyncWriteExt;
        let path = std::env::var_os("TEMPO_TEST_STOCKFISH").context("set TEMPO_TEST_STOCKFISH")?;
        let engine = Stockfish::new(path.into());
        let admission = Semaphore::new(1);
        async fn request(engine:&Stockfish, admission:&Semaphore, fen:&str, root:Option<String>)
            -> Result<wire::SparRootsReply> {
            let (mut client,server)=UnixStream::pair()?;
            let body=wire::EngineRequest {fen:fen.into(), mode:wire::EngineMode::SparRoots {
                history:wire::PositionHistory{start:fen.into(),moves:vec![]},
                remaining_ms:if root.is_some(){5000}else{wire::QUICK_MAX_MILLIS},root,
            }};
            let mut frame=serde_json::to_vec(&body)?;frame.push(b'\n');
            let (served,reply)=tokio::join!(serve_engine(server,engine,admission,EngineService::Analysis,Instant::now()),async{
                client.write_all(&frame).await?;
                wire::read::<wire::SparRootsReply>(&mut client).await
            });
            served?;
            Ok(reply?)
        }
        for (fen,played) in [
            ("6k1/6P1/7p/8/5K2/3Q3P/1rp4n/8 b - - 0 1","c2c1q"),
            ("4k3/8/8/n7/8/8/8/R3K3 w - - 0 1","e1e2"),
        ] {
            let began=Instant::now();
            let wire::SparRootsReply::Evaluated{engine:identity,depth,lines}=request(&engine,&admission,fen,None).await? else {
                anyhow::bail!("No complete native quick frame at {fen}");
            };
            let quick_ms=began.elapsed().as_millis();
            ensure!(lines.iter().any(|line|line.first_move==played),"Missing played root");
            for line in &lines {ensure!(line.variation.first()==Some(&line.first_move),"Missing continuation");}
            let began=Instant::now();
            let mut restricted=Vec::new();
            for line in &lines {
                let wire::SparRootsReply::Evaluated{engine:current,depth,mut lines}=request(&engine,&admission,fen,Some(line.first_move.clone())).await? else {
                    anyhow::bail!("Restricted root unavailable");
                };
                assert_eq!(current,identity);
                assert_eq!(depth,wire::FORK_COMPARISON_DEPTH);
                assert_eq!(lines.len(),1);
                restricted.push(lines.remove(0));
            }
            println!("Spar sample fen={fen} played={played} quick_depth={depth} roots={} quick_ms={quick_ms} restricted_ms={} quick_scores={} restricted_scores={}",
                lines.len(),began.elapsed().as_millis(),serde_json::to_string(&lines)?,serde_json::to_string(&restricted)?);
            assert_eq!(admission.available_permits(),1);
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "needs a host-provisioned Stockfish 19 binary"]
    async fn native_threat_pair_finds_the_opposing_mate() {
        use tokio::io::AsyncWriteExt;

        let path = std::env::var_os("TEMPO_TEST_STOCKFISH").expect("set TEMPO_TEST_STOCKFISH");
        let engine = Stockfish::new(path.into());
        let admission = Semaphore::new(1);
        let (mut client, server) = UnixStream::pair().unwrap();
        let first = "rnbqkbnr/pppp1ppp/8/4p3/6P1/5P2/PPPPP2P/RNBQKBNR w KQkq - 0 3";
        let second = first.replace(" w ", " b ");
        let request = wire::EngineRequest {
            fen: first.into(),
            mode: wire::EngineMode::ThreatPair { second_fen: second, remaining_ms: wire::THREAT_MAX_MILLIS },
        };
        let mut frame = serde_json::to_vec(&request).unwrap();
        frame.push(b'\n');
        let (served, response) = tokio::join!(
            serve_engine(server, &engine, &admission, EngineService::Analysis, Instant::now()),
            async {
                client.write_all(&frame).await.unwrap();
                wire::read::<wire::ThreatPairReply>(&mut client).await.unwrap()
            },
        );
        served.unwrap();
        let wire::ThreatPairReply::Evaluated { roots: [before, after] } = response else {
            panic!("Stockfish did not evaluate both turns");
        };
        assert!(matches!(before.score, wire::Score::Centipawns { white } if white < 0));
        assert_eq!(after.first_move, "d8h4");
        assert!(matches!(after.score, wire::Score::Mate { winner: wire::Side::Black, moves: 1 }));
        assert_eq!(admission.available_permits(), 1);
    }

    #[tokio::test]
    #[ignore = "needs a host-provisioned Stockfish 19 binary"]
    async fn native_quick_roots_cover_the_eight_captured_start_positions() {
        let path = std::env::var_os("TEMPO_TEST_STOCKFISH").expect("set TEMPO_TEST_STOCKFISH");
        let engine = Stockfish::new(path.into());
        let admission = Semaphore::new(1);
        for (fen, move_played, expected_roots, setup) in [
            (
                "q3kbnr/6pp/1p6/1Np5/4PPb1/8/PP1P3P/R1B1K1NR b KQk - 0 1",
                "g4h3",
                36,
                true,
            ),
            (
                "q3kbnr/6pp/1p6/1Np5/4PP2/7b/PP1P3P/R1B1K1NR w KQk - 1 2",
                "b5c7",
                21,
                false,
            ),
            (
                "6k1/6p1/5P1p/8/5K2/3Q3P/1rp4n/8 w - - 0 1",
                "f6g7",
                31,
                true,
            ),
            (
                "6k1/6P1/7p/8/5K2/3Q3P/1rp4n/8 b - - 0 1",
                "c2c1q",
                18,
                false,
            ),
            (
                "3k2r1/1pp2Qp1/p4n2/n7/4PpB1/2q4P/P4P2/1K5R b - - 0 1",
                "f6g4",
                39,
                true,
            ),
            (
                "3k2r1/1pp2Qp1/p7/n7/4Ppn1/2q4P/P4P2/1K5R w - - 0 2",
                "h1d1",
                28,
                false,
            ),
            (
                "rnbq1r2/1ppp2kp/3n4/3B4/pP6/N1PpB3/P6P/R3K1R1 b Q - 0 1",
                "g7h8",
                3,
                true,
            ),
            (
                "rnbq1r1k/1ppp3p/3n4/3B4/pP6/N1PpB3/P6P/R3K1R1 w Q - 1 2",
                "e3d4",
                44,
                false,
            ),
        ] {
            let reply = request_quick(&engine, &admission, fen).await;
            let wire::QuickRootsReply::Evaluated {
                engine,
                depth,
                lines,
            } = reply
            else {
                panic!(
                    "no complete quick evidence for {move_played}: {:?}",
                    serde_json::to_string(&reply)
                );
            };
            assert_eq!(engine, "Stockfish 19");
            assert!((wire::QUICK_MIN_DEPTH..=wire::QUICK_MAX_DEPTH).contains(&depth));
            assert_eq!(lines.len(), expected_roots);
            let candidate = lines
                .iter()
                .find(|line| line.first_move == move_played)
                .unwrap();
            if setup {
                let mover = if fen.split_whitespace().nth(1) == Some("w") {
                    wire::Side::White
                } else {
                    wire::Side::Black
                };
                assert!(
                    match (lines[0].score, candidate.score) {
                        (
                            wire::Score::Centipawns { white: best },
                            wire::Score::Centipawns { white: actual },
                        ) => {
                            let loss = if mover == wire::Side::White {
                                best - actual
                            } else {
                                actual - best
                            };
                            loss >= 300
                        }
                        (wire::Score::Centipawns { .. }, wire::Score::Mate { winner, .. }) =>
                            winner != mover,
                        _ => false,
                    },
                    "{move_played} did not show decisive loss at depth {depth}"
                );
            } else {
                assert_eq!(lines[0].first_move, move_played);
            }
            eprintln!("{move_played}: depth {depth}, {expected_roots} exact roots");
        }
    }
}
