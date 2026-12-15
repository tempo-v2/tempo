//! Private evidence handoff. The server never loads or spawns an engine.
use crate::{
    capture_publication::{self, NeedsPacing, PreparedMaterial, PublicationPermit},
    db::Database,
    maintenance_pacing::PublicationPacing,
    queue_store,
    tactic_qualification::Evidence,
    tactic_worker_protocol::{self as wire, Request, Work},
    writer::{BeforeCommitRollback, Unavailable, Writer, bounded_transaction},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs::{self, DirBuilder},
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, FileTypeExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    net::{UnixListener, UnixStream},
    sync::watch,
    task::JoinHandle,
    time::timeout_at,
};

const IO_DEADLINE: Duration = Duration::from_secs(2);
const SUBMIT_REPLY_MARGIN: Duration = Duration::from_millis(100);

#[derive(Debug)]
struct QueueDeferred;

impl std::fmt::Display for QueueDeferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Prepared Study order is being offered or rebuilt")
    }
}

impl std::error::Error for QueueDeferred {}

pub struct Handoff {
    pub owner: u32,
    work: JoinHandle<Result<()>>,
    status: Option<JoinHandle<Result<()>>>,
    glyph: Option<JoinHandle<Result<()>>>,
    cache: Option<JoinHandle<Result<()>>>,
}

impl Handoff {
    pub async fn join(self) -> Result<()> {
        async fn finish(task: Option<JoinHandle<Result<()>>>) -> Result<()> {
            match task {
                Some(task) => task.await?,
                None => Ok(()),
            }
        }
        let (work, status, glyph, cache) = tokio::join!(
            self.work, finish(self.status), finish(self.glyph), finish(self.cache)
        );
        if let Err(error) = cache {
            eprintln!("Stockfish cache stopped: {error:#}");
        }
        work??;
        if let Err(error) = glyph {
            eprintln!("Move glyph batch stopped with an error: {error:#}");
        }
        status
    }
}

pub fn start(database: &Path, writer: Writer, stop: watch::Receiver<bool>) -> Result<Handoff> {
    let path = wire::socket_path(database);
    let directory = path.parent().context("Missing tactic worker directory")?;
    match DirBuilder::new().mode(0o700).create(directory) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err.into()),
    }
    let owner = wire::private_directory_owner(database)?;
    // The caller holds the exclusive database lock through shutdown.
    let work = listen(
        bind(&path)?,
        database.to_owned(),
        writer.clone(),
        Lane::Publication,
        stop.clone(),
    );
    let status = match bind(&wire::status_path(database)) {
        Ok(status) => Some(listen(
            status,
            database.to_owned(),
            writer.clone(),
            Lane::Status,
            stop.clone(),
        )),
        Err(error) => {
            eprintln!("Tactic worker status unavailable: {error:#}");
            None
        }
    };
    let cache = bind(&wire::stockfish_cache_path(database)).ok().map(|socket| {
        listen(socket, database.to_owned(), writer.clone(), Lane::Cache, stop.clone())
    });
    let glyph = match bind(&wire::glyph_path(database)) {
        Ok(socket) => Some(listen(
            socket,
            database.to_owned(),
            writer,
            Lane::Glyph,
            stop,
        )),
        Err(error) => {
            eprintln!("Move glyph batch unavailable: {error:#}");
            None
        }
    };
    Ok(Handoff {
        owner,
        work,
        status,
        glyph,
        cache,
    })
}

fn bind(path: &Path) -> Result<UnixListener> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => fs::remove_file(path)?,
        Ok(_) => anyhow::bail!("Tactic worker path is occupied"),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    Ok(UnixListener::bind(path)?)
}

#[derive(Clone, Copy)]
enum Lane {
    Publication,
    Status,
    Glyph,
    Cache,
}

impl Lane {
    fn accepts(self, request: &Request) -> bool {
        match self {
            Self::Publication => matches!(
                request,
                Request::NextRetained | Request::NextShared | Request::Submit { .. } | Request::Retry { .. }
            ),
            Self::Cache => matches!(request, Request::CacheGet { .. } | Request::CachePut { .. }),
            Self::Status => matches!(request, Request::Status),
            Self::Glyph => matches!(
                request,
                Request::GlyphNext | Request::GlyphSubmit { .. } | Request::GlyphStatus
            ),
        }
    }
}

fn listen(
    listener: UnixListener,
    database: PathBuf,
    writer: Writer,
    lane: Lane,
    mut stop: watch::Receiver<bool>,
) -> JoinHandle<Result<()>> {
    tokio::spawn(async move {
        let pacing = Arc::new(Mutex::new(PublicationPacing::default()));
        loop {
            let (stream, _) = tokio::select! {
                biased;
                _ = stop.wait_for(|stopped| *stopped) => return Ok(()),
                result = listener.accept() => result?,
            };
            if let Err(error) = handle(
                stream,
                database.clone(),
                writer.clone(),
                lane,
                pacing.clone(),
                &mut stop,
            )
            .await
            {
                eprintln!("Tactic worker connection: {error:#}");
            }
        }
    })
}

async fn handle(
    mut stream: UnixStream,
    database: PathBuf,
    writer: Writer,
    lane: Lane,
    pacing: Arc<Mutex<PublicationPacing>>,
    stop: &mut watch::Receiver<bool>,
) -> Result<()> {
    let budget = if matches!(lane, Lane::Cache) {
        Duration::from_millis(50)
    } else if matches!(lane, Lane::Status) {
        Duration::from_millis(250)
    } else {
        IO_DEADLINE
    };
    let deadline = Instant::now() + budget;
    let request = tokio::select! {
        biased;
        _ = stop.wait_for(|stopping| *stopping) => return Ok(()),
        result = timeout_at(deadline.into(), wire::read(&mut stream)) => result??,
    };
    if !lane.accepts(&request) {
        tokio::time::timeout_at(
            deadline.into(),
            wire::send(&mut stream, &json!({"status":"unsupported"})),
        )
        .await??;
        return Ok(());
    }
    let work_deadline = if matches!(
        request,
        Request::Submit { .. } | Request::GlyphSubmit { .. }
    ) {
        deadline - SUBMIT_REPLY_MARGIN
    } else {
        deadline
    };
    let mut task = tokio::task::spawn_blocking(move || {
        dispatch(request, &database, &writer, pacing, work_deadline)
    });
    let reply = match timeout_at(deadline.into(), &mut task).await {
        Ok(reply) => join_dispatch(reply)?,
        Err(_) => {
            // Close the delivery on time and keep this listener's slot until the
            // physical task has stopped, including a commit already in progress.
            drop(stream);
            task.abort();
            let _ = join_dispatch(task.await);
            return Err(crate::writer::Unavailable.into());
        }
    };
    let response = match reply {
        Ok(reply) => reply,
        Err(error) if error.is::<capture_publication::InvalidEvidence>() => {
            serde_json::to_value(wire::SubmitReply::InvalidEvidence)?
        }
        Err(error) if error.is::<capture_publication::StaleWork>() => {
            serde_json::to_value(wire::SubmitReply::StaleWork)?
        }
        Err(error) if error.is::<crate::writer::Unavailable>() || sqlite_busy(&error) => {
            json!({"status":"unavailable"})
        }
        Err(error) => {
            eprintln!("Tactic worker request: {error:#}");
            json!({"status":"error"})
        }
    };
    ensure!(Instant::now() < deadline, crate::writer::Unavailable);
    timeout_at(deadline.into(), wire::send(&mut stream, &response)).await??;
    Ok(())
}

fn join_dispatch<T>(outcome: Result<T, tokio::task::JoinError>) -> Result<T> {
    match outcome {
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        outcome => Ok(outcome?),
    }
}

fn sqlite_busy(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(cause.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(failure, _)) if matches!(failure.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked))
    })
}

// Only callers that know the submission did not reach commit may use this reply.
fn uncommitted_submit(error: anyhow::Error, deadline: Instant) -> Result<Value> {
    if error.is::<capture_publication::PendingMateAudit>() {
        return Ok(serde_json::to_value(wire::SubmitReply::Retry {
            error: wire::Failure::Busy,
        })?);
    }
    if error.is::<capture_publication::InvalidEvidence>()
        || error.is::<capture_publication::StaleWork>()
        || sqlite_busy(&error)
    {
        return Err(error);
    }
    let reason = if Instant::now() >= deadline || error.is::<crate::writer::Unavailable>() {
        wire::Failure::Timeout
    } else {
        wire::Failure::Protocol
    };
    eprintln!("Tactic submission rejected before commit: {error:#}");
    Ok(serde_json::to_value(wire::SubmitReply::Retry {
        error: reason,
    })?)
}

fn committed_submit(outcome: String) -> Result<Value> {
    Ok(serde_json::to_value(wire::SubmitReply::Ok {
        outcome: serde_json::from_value(Value::String(outcome))?,
    })?)
}

fn apply_submission(
    db: &mut rusqlite::Connection,
    work: &Work,
    evidence: &Evidence,
    prepared: Option<&PreparedMaterial>,
    safety: Option<&capture_publication::MaterialAuditSafety>,
    deadline: Instant,
    pacing: &Mutex<PublicationPacing>,
) -> Result<String> {
    apply_with_pacing(db, deadline, pacing, |tx, permit| {
        capture_publication::publish(tx, work, evidence, prepared, safety, permit)
    })
}

fn apply_with_pacing(
    db: &mut rusqlite::Connection,
    deadline: Instant,
    pacing: &Mutex<PublicationPacing>,
    apply: impl Fn(&rusqlite::Transaction<'_>, PublicationPermit)
        -> Result<(String, tempo_activity_wire::QueueAdmissions)>,
) -> Result<String> {
    let (outcome, admissions) = bounded_transaction(db, deadline, |tx| {
        let before = tx.total_changes();
        tx.execute_batch("SAVEPOINT tactic_pacing")?;
        let outcome = match apply(tx, PublicationPermit::Probe) {
            Ok(outcome) => {
                tx.execute_batch("RELEASE tactic_pacing")?;
                Ok(outcome)
            }
            Err(error) if error.is::<NeedsPacing>() => {
                tx.execute_batch("ROLLBACK TO tactic_pacing; RELEASE tactic_pacing")?;
                ensure!(
                    tx.total_changes() - before <= crate::catalog::ONLINE_WRITE_LIMIT as u64,
                    "Tactic admission probe exceeds its transaction row budget"
                );
                ensure!(Instant::now() < deadline, Unavailable);
                let ready = queue_store::maintenance_order(tx, chrono::Utc::now().timestamp())?;
                ensure!(pacing.lock().unwrap().admit(Instant::now(), ready), QueueDeferred);
                apply(tx, PublicationPermit::Granted)
            }
            Err(error) => Err(error),
        }?;
        // SQLite counts rolled-back changes as well as committed candidates.
        ensure!(
            tx.total_changes() - before <= crate::catalog::ONLINE_WRITE_LIMIT as u64,
            "Tactic submission exceeds its transaction row budget"
        );
        Ok(outcome)
    })?;
    admissions.emit();
    Ok(outcome)
}

fn submit_simple(
    work: Work, evidence: &Evidence, followups: &[wire::ScoredPosition], database: &Path,
    writer: &Writer, pacing: Arc<Mutex<PublicationPacing>>, now: i64, deadline: Instant,
) -> Result<Value> {
    use capture_publication::simplest::{self, Prepared};
    let preparation = (|| {
        let db = Database::read_with_busy_timeout(database, Duration::ZERO)?;
        db.progress_handler(100, Some(move || Instant::now() >= deadline));
        let snapshot = db.unchecked_transaction()?;
        simplest::prepare(&snapshot, &work, evidence, followups, deadline)
    })();
    let prepared = match preparation {
        Ok(Prepared::Replay(outcome)) => return committed_submit(outcome),
        Ok(Prepared::NeedPosition(fen)) => {
            return Ok(serde_json::to_value(wire::SubmitReply::NeedPosition { fen })?);
        }
        Ok(prepared) => prepared,
        Err(error) => return uncommitted_submit(error, deadline),
    };
    let admission = writer.submit_before(true, deadline, None, move |db| {
        apply_with_pacing(db, deadline, &pacing, |tx, permit| {
            simplest::apply(tx, &work, &prepared, permit, now)
        })
    })?;
    let outcome = match tokio::runtime::Handle::current().block_on(admission.wait()) {
        Err(error) if error.is::<QueueDeferred>() => {
            return Ok(serde_json::to_value(wire::SubmitReply::QueueDeferred)?);
        }
        Err(error) if error.is::<BeforeCommitRollback>() || error.is::<capture_publication::StaleWork>() => {
            return uncommitted_submit(error, deadline);
        }
        result => result?,
    };
    committed_submit(outcome)
}

fn validate_cache_key(key: &str) -> Result<()> {
    ensure!(
        key.len() == 64 && key.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "Invalid Stockfish analysis digest"
    );
    Ok(())
}

fn dispatch(
    request: Request,
    database: &Path,
    writer: &Writer,
    pacing: Arc<Mutex<PublicationPacing>>,
    deadline: Instant,
) -> Result<Value> {
    ensure!(Instant::now() < deadline, crate::writer::Unavailable);
    let now = chrono::Utc::now().timestamp();
    match request {
        Request::CacheGet { key } => {
            use rusqlite::OptionalExtension;
            validate_cache_key(&key)?;
            let db = Database::read_with_busy_timeout(database, Duration::ZERO)?;
            let frame: Option<String> = db.query_row(
                "SELECT frame FROM stockfish_cache WHERE digest=?1",
                [key],
                |row| row.get(0),
            ).optional()?;
            Ok(match frame {
                Some(frame) => serde_json::from_str(&frame)?,
                None => Value::Null,
            })
        }
        Request::CachePut { key, frame } => {
            validate_cache_key(&key)?;
            let frame = serde_json::to_string(&frame)?;
            ensure!(frame.len() <= 32768, "Stockfish frame exceeds cache budget");
            tokio::runtime::Handle::current().block_on(writer.optional_until(deadline, move |db| {
                bounded_transaction(db, deadline, |tx| {
                    let sequence = tx.query_row(
                        "INSERT OR REPLACE INTO stockfish_cache(digest,frame) VALUES(?1,?2)
                         RETURNING sequence",
                        (key, frame),
                        |row| row.get::<_, i64>(0),
                    )?;
                    tx.execute("DELETE FROM stockfish_cache WHERE sequence<=?1", [sequence - 4096])?;
                    Ok(())
                })
            }))?;
            Ok(Value::Null)
        }
        Request::NextRetained | Request::NextShared => {
            let db = Database::read_with_busy_timeout(database, Duration::ZERO)?;
            db.progress_handler(100, Some(move || Instant::now() >= deadline));
            let snapshot = db.unchecked_transaction()?;
            if matches!(request, Request::NextShared) {
                capture_publication::worker_shared_offer(
                    &snapshot,
                    now,
                    crate::game_pipeline::collection_admission(&snapshot),
                )
            } else {
                capture_publication::worker_retained_offer(&snapshot, now)
            }
        }
        Request::Status => {
            let db = Database::read_with_busy_timeout(database, Duration::ZERO)?;
            db.progress_handler(100, Some(move || Instant::now() >= deadline));
            Ok(json!({"status":"ok","counts":capture_publication::status(&db)?}))
        }
        Request::GlyphStatus | Request::GlyphNext => {
            let db = Database::read_with_busy_timeout(database, Duration::ZERO)?;
            db.progress_handler(100, Some(move || Instant::now() >= deadline));
            if matches!(request, Request::GlyphStatus) {
                Ok(json!({"status":"ok", "counts":crate::move_glyph_batch::status(&db)?}))
            } else {
                Ok(json!({"status":"ok", "work":crate::move_glyph_batch::offer(&db, now)?}))
            }
        }
        Request::GlyphSubmit {
            work,
            frame,
            defense,
        } => {
            let db = Database::read_with_busy_timeout(database, Duration::ZERO)?;
            db.progress_handler(100, Some(move || Instant::now() >= deadline));
            let snapshot = db.unchecked_transaction()?;
            let prepared = crate::move_glyph_batch::prepare(&snapshot, &work, frame, defense, now)?;
            drop(snapshot);
            if let Some(prepared) = prepared {
                let admission = writer.submit_before(true, deadline, None, move |db| {
                    crate::move_glyph_batch::apply(db, work, prepared, now)
                })?;
                tokio::runtime::Handle::current().block_on(admission.wait())?;
            }
            Ok(json!({"status":"ok"}))
        }
        Request::Submit {
            work,
            evidence,
            followups,
        } => {
            let Ok(evidence) = serde_json::from_value(evidence) else {
                return Ok(serde_json::to_value(wire::SubmitReply::InvalidEvidence)?);
            };
            if matches!(work.kind, wire::FindingKind::Simple { .. }) {
                return submit_simple(work, &evidence, &followups, database, writer, pacing, now, deadline);
            }
            let preparation = (|| {
                let db = Database::read_with_busy_timeout(database, Duration::ZERO)?;
                db.progress_handler(100, Some(move || Instant::now() >= deadline));
                let snapshot = db.unchecked_transaction()?;
                let preparation = capture_publication::prepare_submission(
                    &snapshot, &work, &evidence, &followups, deadline,
                )?;
                let safety = if work.kind == wire::FindingKind::Capture
                    && !matches!(preparation, Some(PreparedMaterial::Committed(_)))
                    && crate::game_mates::material_claim(&snapshot, &work.game, work.ply)?
                        == crate::game_mates::MaterialClaim::AwaitingCapture
                {
                    capture_publication::prepare_material_audit_safety(
                        &snapshot, &work.game, work.ply, deadline,
                    )?
                } else {
                    None
                };
                Ok((preparation, safety))
            })();
            let (prepared, safety) = match preparation {
                Ok((Some(capture_publication::PreparedMaterial::Committed(outcome)), _)) => {
                    return committed_submit(outcome);
                }
                Ok((Some(capture_publication::PreparedMaterial::NeedPosition(fen)), _)) => {
                    return Ok(serde_json::to_value(wire::SubmitReply::NeedPosition {
                        fen,
                    })?);
                }
                Ok((Some(capture_publication::PreparedMaterial::NeedForkComparison(roots)), _)) => {
                    return Ok(serde_json::to_value(
                        wire::SubmitReply::NeedForkComparison { roots },
                    )?);
                }
                Ok(prepared) => prepared,
                Err(error) => return uncommitted_submit(error, deadline),
            };
            let admission = writer.submit_before(true, deadline, None, move |db| {
                apply_submission(db, &work, &evidence, prepared.as_ref(), safety.as_ref(), deadline, &pacing)
            })?;
            let outcome = match tokio::runtime::Handle::current().block_on(admission.wait()) {
                Err(error) if error.is::<QueueDeferred>() => {
                    return Ok(serde_json::to_value(wire::SubmitReply::QueueDeferred)?);
                }
                Err(error) if error.is::<BeforeCommitRollback>() => {
                    return uncommitted_submit(error, deadline);
                }
                result => result?,
            };
            committed_submit(outcome)
        }
        Request::Retry { work, error } => {
            let admission = writer.submit_before(true, deadline, None, move |db| {
                if matches!(work.kind, wire::FindingKind::Simple { .. }) {
                    return bounded_transaction(db, deadline, |tx| {
                        capture_publication::simplest::retry(tx, &work, error, now)
                    });
                }
                capture_publication::retry(db, &work, error, now, deadline)
            })?;
            tokio::runtime::Handle::current().block_on(admission.wait())?;
            Ok(json!({"status":"ok"}))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_game_line_verdict_settles_without_queue_reads() -> Result<()> {
        use crate::{
            capture_publication::test_support::{fixture_evidence, test_deadline},
            chess::{self, line_tactics},
            games,
            scanner::LineFinding,
        };
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("game-line.sqlite3");
        let mut db = Database::predecessor(&path, crate::db::TACTIC_DETECTOR_SCHEMA)?;
        let fen = "4k3/8/8/4n3/8/8/8/R6K w - - 0 1";
        let pgn = format!(
            "[White \"Learner\"]\n[Black \"Other\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n1. Ra2 1/2-1/2"
        );
        let archived =
            games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
        let games::Acceptance::Added(game) = games::accept_game(&db, &archived)? else {
            panic!("fixture game should be new");
        };
        let board = chess::position(fen)?;
        let finding = LineFinding {
            ply: 0,
            position: chess::position_id(&board),
            played: "a1a2".into(),
            fen: fen.into(),
            roots: line_tactics::roots(&board, line_tactics::Family::Pin, test_deadline())?,
        };
        let admit = |db: &mut rusqlite::Connection, version| -> Result<_> {
            let tx = db.transaction()?;
            assert_eq!(
                capture_publication::record_line(&tx, "pin", version, &game, &finding)?,
                1
            );
            tx.commit()?;
            let work = capture_publication::next(db, 0)?.context("addressed pin finding")?;
            let evidence = fixture_evidence(&work, "a1e1")?;
            let prepared = capture_publication::prepare_submission(
                db,
                &work,
                &evidence,
                &[],
                test_deadline(),
            )?;
            assert!(matches!(prepared, Some(PreparedMaterial::Lesson { .. })));
            Ok((work, evidence, prepared))
        };
        let pacing = Mutex::default();
        let current = |db: &rusqlite::Connection| -> Result<(String, String, u16)> {
            Ok(db.query_row(
                "SELECT card,version,preference FROM game_line_tactic_publication",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?)
        };

        let (work, evidence, prepared) = admit(&mut db, 1)?;
        assert!(matches!(
            queue_store::maintenance_order(&db, chrono::Utc::now().timestamp())?,
            queue_store::MaintenanceOrder::Preparing
        ));
        let error = apply_submission(
            &mut db,
            &work,
            &evidence,
            prepared.as_ref(),
            None,
            test_deadline(),
            &pacing,
        )
        .expect_err("a new lesson must wait for a prepared Queue");
        assert!(error.is::<QueueDeferred>(), "{error:#}");
        assert_eq!(
            capture_publication::next(&db, 0)?.unwrap().token,
            work.token
        );

        while !queue_store::seed_batch(&mut db)? {}
        crate::daily_store::prepare_test_day(&mut db, chrono::Utc::now().timestamp())?;
        assert_eq!(
            apply_submission(
                &mut db,
                &work,
                &evidence,
                prepared.as_ref(),
                None,
                test_deadline(),
                &pacing
            )?,
            "published"
        );
        let publication = current(&db)?;
        db.execute(
            "UPDATE prepared_queue_state SET ready=0 WHERE singleton=1",
            [],
        )?;
        let (work, evidence, prepared) = admit(&mut db, 2)?;
        assert!(matches!(
            queue_store::maintenance_order(&db, chrono::Utc::now().timestamp())?,
            queue_store::MaintenanceOrder::Preparing
        ));
        let set_rank = |db: &rusqlite::Connection, rank| -> Result<()> {
            assert_eq!(
                db.execute(
                    "UPDATE game_line_tactic_publication SET preference=?1 WHERE card=?2",
                    rusqlite::params![rank, publication.0],
                )?,
                1
            );
            Ok(())
        };
        set_rank(&db, line_tactics::Kind::DiscoveredAttack.route_preference())?;
        let before = db.total_changes();
        let error = apply_submission(
            &mut db,
            &work,
            &evidence,
            prepared.as_ref(),
            None,
            test_deadline(),
            &pacing,
        )
        .expect_err("a preferred replacement must wait for a prepared Queue");
        assert!(error.is::<QueueDeferred>(), "{error:#}");
        assert_eq!(db.total_changes(), before);
        assert_eq!(
            capture_publication::next(&db, 0)?.unwrap().token,
            work.token
        );
        set_rank(&db, publication.2)?;
        assert_eq!(current(&db)?, publication);
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|context: AuthContext<'_>| {
            // Only the addressed finding, proof precedence, and Catalog claim
            // can participate. Queue state and all Catalog writes are denied.
            let allowed = match context.action {
                AuthAction::Select
                | AuthAction::Function { .. }
                | AuthAction::Transaction { .. }
                | AuthAction::Savepoint { .. }
                | AuthAction::Pragma {
                    pragma_name: "busy_timeout" | "user_version",
                    ..
                }
                | AuthAction::Update {
                    table_name: "line_tactic_findings",
                    column_name:
                        "outcome" | "evidence" | "last_error" | "verified_move" | "learner_mate",
                } => true,
                AuthAction::Read {
                    table_name,
                    column_name,
                } => {
                    let columns: &[&str] = match table_name {
                        "metadata" => &["dataset"],
                        "line_tactic_findings" => &[
                            "id",
                            "game_id",
                            "ply",
                            "detector",
                            "detector_version",
                            "position_id",
                            "played_move",
                            "fen",
                            "roots",
                            "outcome",
                            "learner_mate",
                        ],
                        "game_mate_findings" => &["game_id", "ply"],
                        "game_mate_audit" => &["card", "outcome"],
                        "tactics" => &["id", "game_id", "game_ply", "retired", "route"],
                        "game_line_tactic_publication" => &["card", "version", "preference"],
                        "lichess_cards" => &["card", "version"],
                        "capture_answer_recheck" => &["game_id", "ply", "outcome"],
                        "fork_findings" => &[
                            "game_id",
                            "ply",
                            "learner_mate",
                            "detector_version",
                            "fen",
                            "position_id",
                            "played_move",
                            "roots",
                            "outcome",
                        ],
                        "fork_payoff_recheck" => &["game_id", "ply", "learner_mate"],
                        "capture_qualification" => &[
                            "game_id",
                            "ply",
                            "detector_version",
                            "policy_version",
                            "outcome",
                        ],
                        "missed_captures" => &[
                            "game_id",
                            "ply",
                            "detector_version",
                            "fen",
                            "position_id",
                            "played_move",
                            "captures",
                        ],
                        "archived_capture_positions" => {
                            &["game_id", "ply", "detector_version", "fen"]
                        }
                        _ => &[],
                    };
                    columns.contains(&column_name)
                }
                _ => false,
            };
            if allowed {
                Authorization::Allow
            } else {
                Authorization::Deny
            }
        }));
        let before = db.total_changes();
        assert_eq!(
            apply_submission(
                &mut db,
                &work,
                &evidence,
                prepared.as_ref(),
                None,
                test_deadline(),
                &pacing
            )?,
            "kept"
        );
        assert_eq!(db.total_changes() - before, 1);
        assert_eq!(
            apply_submission(&mut db, &work, &evidence, None, None, test_deadline(), &pacing)?,
            "kept"
        );
        assert_eq!(db.total_changes() - before, 1);
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        assert_eq!(current(&db)?, publication);
        let verdicts: Vec<(i64, String)> = db
            .prepare("SELECT detector_version,outcome FROM line_tactic_findings ORDER BY detector_version")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        assert_eq!(verdicts, [(1, "published".into()), (2, "kept".into())]);
        Ok(())
    }

    #[tokio::test]
    async fn tactic_socket_unopenable_preparation_is_a_definite_rejection() -> Result<()> {
        let dir = tempfile::tempdir_in("/tmp")?;
        let (mut client, server) = UnixStream::pair()?;
        let writer = Writer::start(rusqlite::Connection::open_in_memory()?, None)?;
        let (_shutdown, mut stop) = watch::channel(false);
        let submit = Request::Submit {
            work: wire::Work {
                kind: wire::FindingKind::Fork,
                game: "finding".into(),
                ply: 0,
                token: "version".into(),
                fen: "position".into(),
                depth: 10,
            },
            evidence: json!({"status":"terminal"}),
            followups: vec![],
        };
        let (handled, reply) = tokio::join!(
            handle(
                server,
                dir.path().join("missing-db"),
                writer,
                Lane::Publication,
                Arc::default(),
                &mut stop
            ),
            async {
                wire::send(&mut client, &submit).await?;
                wire::read::<Value>(&mut client).await
            }
        );
        handled?;
        assert_eq!(reply?, json!({"status":"retry","error":"protocol"}));
        Ok(())
    }
}
