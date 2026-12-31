//! Store capabilities for the interactive Study surface.
//! Bind each route to one addressed operation before passing it to the handler.
pub(crate) use super::{Command, Query, StudyCommand};
use super::practice::{self, Address, deliver};
use crate::review::Acceptance;
use crate::study::{AnswerIntentV1, Review};
use crate::study_store;
use crate::{daily_store, full_line, opening_line, optional_read, review, writer::Writer};
use serde_json::Value;
use std::path::PathBuf;

pub(crate) fn contrast(writer: Writer) -> StudyCommand<(Value, bool), Value> {
    StudyCommand {
        writer,
        apply: review::contrast_command,
    }
}

pub(crate) fn next(writer: Writer) -> StudyCommand<review::Selection, Option<Review>> {
    StudyCommand {
        writer,
        apply: review::select_next,
    }
}

pub(crate) fn opening_focus(
    writer: Writer,
) -> Command<daily_store::focus::Command, daily_store::focus::Delivery> {
    Command {
        writer,
        apply: |db, input| daily_store::focus::apply(db, input, chrono::Utc::now().timestamp()),
    }
}

pub(crate) fn opening_focus_status(database: PathBuf) -> Query<String, daily_store::focus::Status> {
    Query {
        database,
        slot: optional_read::Reader::OpeningStudyFocus,
        read: |db, dataset| {
            let tx = db.transaction()?;
            crate::db::check_dataset(&tx, &dataset)?;
            daily_store::focus::status(&tx, chrono::Utc::now().timestamp())
        },
    }
}

pub(crate) fn opening_focus_unseen(
    database: PathBuf,
) -> Query<String, Option<daily_store::focus::Availability>> {
    Query {
        database,
        slot: optional_read::Reader::OpeningStudyFocusAvailability,
        read: |db, dataset| {
            let tx = db.transaction()?;
            crate::db::check_dataset(&tx, &dataset)?;
            daily_store::focus::unseen(&tx, chrono::Utc::now().timestamp())
        },
    }
}

pub(crate) async fn answer(
    writer: Writer, database: PathBuf, input: AnswerIntentV1,
) -> anyhow::Result<Vec<u8>> {
    let address = Address::Answer { attempt: input.attempt };
    let dataset = input.dataset.clone();
    match writer.study(move |db| review::accept_answer(db, input)).await? {
        Acceptance::Fresh(view) => Ok(serde_json::to_vec(&view)?),
        Acceptance::Replay(receipt) => deliver(database, dataset, address, move |tx, _| {
            crate::study_disclosure::check_tactic_root(tx, &receipt.fen)?;
            study_store::retained_answer(tx, receipt)
        }).await,
    }
}

pub(crate) struct OpeningDelivery {
    writer: Writer,
    database: PathBuf,
}

pub(crate) fn opening_line(writer: Writer, database: PathBuf) -> OpeningDelivery {
    OpeningDelivery { writer, database }
}

impl OpeningDelivery {
    pub(crate) async fn execute(&self, input: opening_line::Command) -> anyhow::Result<Vec<u8>> {
        let (dataset, run, revision) = (input.dataset.clone(), input.run, input.revision);
        let acceptance = self
            .writer
            .study(move |db| review::accept_opening(db, input, chrono::Utc::now().timestamp()))
            .await?;
        let command = match acceptance {
            review::OpeningAcceptance::Fresh(reply) => return Ok(serde_json::to_vec(&reply)?),
            review::OpeningAcceptance::Replay(command) => command,
        };
        let result = optional_read::read_until(
            optional_read::Reader::OpeningReceipt,
            self.database.clone(),
            move |db, stopped| {
                let tx = db.transaction()?;
                let reply = opening_line::retained_reply(&tx, &command)?;
                if reply.get("view").is_some_and(Value::is_null) {
                    return Ok(reply);
                }
                let hidden = crate::study_disclosure::withheld_opening_positions(&tx)?;
                if opening_line::receipt_overlaps(&tx, run, &reply, &hidden, stopped)? {
                    return Err(crate::study_disclosure::OpeningAnswerWithheld.into());
                }
                Ok(reply)
            },
        )
        .await;
        let code = match result {
            Ok(bytes) => return Ok(bytes),
            Err(error) if error.is::<crate::study_disclosure::OpeningAnswerWithheld>() => {
                "opening_answer_withheld"
            }
            Err(_) => "view_unavailable",
        };
        Ok(serde_json::to_vec(&serde_json::json!({
            "dataset":dataset, "run":run, "revision":revision, "accepted":true, "code":code
        }))?)
    }
}

pub(crate) async fn puzzle_move(
    writer: Writer, database: PathBuf, input: full_line::Move,
) -> anyhow::Result<Vec<u8>> {
    let (play, step) = (input.play, input.step);
    let dataset = input.dataset.clone();
    let accepted = writer.study(move |db| {
        review::accept_move(db, input, review::FullLineSurface::Study, chrono::Utc::now().timestamp())
    }).await?;
    match accepted {
        Acceptance::Fresh(view) => Ok(serde_json::to_vec(&view)?),
        replay => practice::movement(database, dataset, play, step, replay).await,
    }
}

pub(crate) struct AddNew(Writer);

impl AddNew {
    pub(crate) fn new(writer: Writer) -> Self {
        Self(writer)
    }

    pub(crate) async fn execute(
        &self,
        input: daily_store::add_new::Command,
        preparation: impl FnOnce() -> daily_store::add_new::PreparationAvailability + Send + 'static,
    ) -> anyhow::Result<daily_store::add_new::Reply> {
        self.0.foreground(move |db| {
            daily_store::add_new::submit_with_preparation(db, input, chrono::Utc::now().timestamp(), preparation())
        }).await
    }
}

pub(crate) struct RebuildQueue(Writer);

impl RebuildQueue {
    pub(crate) fn new(writer: Writer) -> Self {
        Self(writer)
    }

    pub(crate) async fn execute(
        &self,
        input: daily_store::rebuild::Command,
        preparation: impl FnOnce() -> bool + Send + 'static,
    ) -> anyhow::Result<daily_store::rebuild::Status> {
        self.0.foreground(move |db| daily_store::rebuild::submit(db, input, preparation())).await
    }
}

pub(crate) fn rebuild_status(
    database: PathBuf,
) -> Query<daily_store::rebuild::Query, daily_store::rebuild::Status> {
    Query {
        database,
        slot: optional_read::Reader::QueueRebuildStatus,
        read: daily_store::rebuild::status,
    }
}

pub(crate) fn current(database: PathBuf) -> Query<(), Option<Review>> {
    Query {
        database,
        slot: optional_read::Reader::CurrentStudy,
        read: |db, ()| {
            let tx = db.transaction()?;
            study_store::current(&tx)
        },
    }
}

pub(crate) fn opening_label(database: PathBuf) -> Query<opening_line::RunQuery, Option<String>> {
    Query {
        database,
        slot: optional_read::Reader::OpeningLabel,
        read: |db, query| {
            let tx = db.transaction()?;
            let Some((repertoire, color)) = opening_line::label_address(&tx, query)? else {
                return Ok(None);
            };
            crate::catalog::repertoire_label(&tx, &repertoire, &color)
        },
    }
}

#[derive(serde::Deserialize)]
pub(crate) struct TacticTitleQuery {
    dataset: String,
    attempt: i64,
}

pub(crate) fn tactic_title(database: PathBuf) -> Query<TacticTitleQuery, Option<String>> {
    Query {
        database,
        slot: optional_read::Reader::TacticTitle,
        read: |db, query| {
            let tx = db.transaction().map_err(|_| optional_read::Unavailable)?;
            let dataset = crate::db::dataset(&tx).map_err(|_| optional_read::Unavailable)?;
            crate::study::check_dataset(Some(&query.dataset), &dataset)?;
            let project = || -> anyhow::Result<Option<String>> {
                if study_store::state(&tx)? != Some(query.attempt)
                    || opening_line::has_current(&tx)?
                    || crate::full_line_store::for_review(&tx, query.attempt)?.is_some()
                {
                    return Ok(None);
                }
                let Some(card) = study_store::answered_tactic(&tx, query.attempt)? else {
                    return Ok(None);
                };
                crate::catalog::tactic_title(&tx, &card)
            };
            project().map_err(|_| optional_read::Unavailable.into())
        },
    }
}

pub(crate) fn opening_handoff(database: PathBuf) -> Query<opening_line::StepQuery, bool> {
    Query {
        database,
        slot: optional_read::Reader::OpeningHandoff,
        read: |db, step| {
            let tx = db.transaction()?;
            opening_line::require_accepted_leave(&tx, step)?;
            Ok(opening_line::has_current(&tx)? || study_store::has_successor(&tx)?)
        },
    }
}

pub(crate) fn game_departure(
    database: PathBuf,
) -> Query<crate::opening_line::StepQuery, Option<crate::game_departure::Cue>> {
    Query {
        database,
        slot: optional_read::Reader::GameDeparture,
        read: |db, step| {
            let tx = db.transaction()?;
            let Some((card, position, version)) = opening_line::disclosed_step(&tx, step)? else {
                return Ok(None);
            };
            crate::game_departure::latest(&tx, &card, &position, &version)
        },
    }
}

pub(crate) fn counts(database: PathBuf) -> Query<(), Option<Value>> {
    Query {
        database,
        slot: optional_read::Reader::Counts,
        read: |db, ()| review::counts(db),
    }
}

pub(crate) fn opening_correction_count(
    database: PathBuf,
) -> Query<(), daily_store::game_openings::correction_count::Summary> {
    Query {
        database,
        slot: optional_read::Reader::OpeningCorrectionCount,
        read: |db, ()| {
            let snapshot = db.transaction()?;
            crate::queue_store::opening_correction_count(&snapshot, chrono::Utc::now().timestamp())
        },
    }
}

pub(crate) fn addition_status(
    database: PathBuf,
) -> Query<(String, String, daily_store::add_new::PreparationAvailability), daily_store::add_new::Reply> {
    Query {
        database,
        slot: optional_read::Reader::StudyAddition,
        read: |db, (request, dataset, available)| {
            let snapshot = db.transaction()?;
            daily_store::add_new::status(&snapshot, &request, &dataset)?.with_preparation(available)
        },
    }
}

#[cfg(test)]
pub(crate) static CURRENT_STUDY_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
mod name_deadline_witness {
    use super::*;
    use crate::db::{self, Database};
    use anyhow::{Context, Result};
    use axum::response::IntoResponse;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use serde_json::json;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn tactical_current_reads_no_catalog_title_columns() -> Result<()> {
        let _admission = CURRENT_STUDY_TEST.lock().await;
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("tactical-current.sqlite3");
        let mut db = Database::init(&database)?;
        let fen = crate::chess::fen(&crate::chess::position("")?);
        db.execute(
            r#"INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES('t','tactic',CAST(x'ff' AS TEXT),'white',?1,'t','["e2e4"]')"#,
            [&fen],
        )?;
        while !crate::queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, chrono::Utc::now().timestamp())?;
        let issued = review::next(
            &mut db,
            crate::study::Next {
                after: None,
                dataset: None,
            },
        )?
        .context("fixture must issue a tactic")?;
        let query = current(database);
        let read = query.read;
        let guarded_current = |restore_old_dependency| {
            optional_read::read(query.slot, query.database.clone(), move |connection| {
                if restore_old_dependency {
                    // Reintroduce the previous Current dependency into its real
                    // SELECT without changing durable data or the runtime query.
                    connection.execute_batch(
                        "CREATE TEMP VIEW study AS
                         SELECT active FROM main.study
                         WHERE (SELECT CASE WHEN title_after_answer=0 THEN title ELSE '' END
                                FROM main.cards WHERE id='t') IS NOT NULL",
                    )?;
                }
                connection.authorizer(Some(|context: AuthContext<'_>| match context.action {
                    AuthAction::Read {
                        table_name: "cards",
                        column_name: "title" | "title_after_answer",
                    } => Authorization::Deny,
                    _ => Authorization::Allow,
                }));
                read(connection, ())
            })
        };

        let rejected = guarded_current(true)
            .await
            .expect_err("the old title read must fail");
        assert!(
            matches!(
                rejected.downcast_ref::<rusqlite::Error>(),
                Some(rusqlite::Error::SqliteFailure(error, _))
                    if error.code == rusqlite::ErrorCode::AuthorizationForStatementDenied
            ),
            "{rejected:#}"
        );

        let blind: Value = serde_json::from_slice(&guarded_current(false).await?)?;
        assert_eq!(blind["attempt"], issued.attempt);
        assert!(blind["result"].is_null());
        review::answer(
            &mut db,
            AnswerIntentV1 {
                attempt: issued.attempt,
                dataset: issued.dataset,
                action: crate::study::AnswerAction::Play("e2e4".into()),
            },
        )?;
        let answered: Value = serde_json::from_slice(&guarded_current(false).await?)?;
        assert_eq!(answered["attempt"], issued.attempt);
        assert_eq!(answered["result"]["rating"], "Good");
        assert!(answered["result"].get("feedback_title").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn issued_current_survives_a_slow_optional_catalog_name() -> Result<()> {
        let _admission = CURRENT_STUDY_TEST.lock().await;
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("current-name-deadline.sqlite3");
        let mut db = Database::init(&database)?;
        let dataset = db::dataset(&db)?;
        crate::catalog::save_opening(
            &db,
            &serde_json::from_value(json!({
                "name": "Fixture",
                "color": "white",
                "route": {"fen": "", "moves": ["e2e4", "e7e5", "g1f3"]}
            }))?,
            None,
        )?;
        crate::queue_store::seed_batch(&mut db)?;
        daily_store::prepare_test_day(&mut db, chrono::Utc::now().timestamp())?;
        review::next(
            &mut db,
            crate::study::Next {
                after: None,
                dataset: Some(dataset),
            },
        )?
        .context("fixture must issue a review")?;

        let query = current(database);
        let baseline: Value = serde_json::from_slice(&query.execute(()).await?)?;
        let run = baseline["opening"]["run"]
            .as_i64()
            .context("fixture must issue an opening run")?;
        let revision = baseline["opening"]["revision"]
            .as_i64()
            .context("fixture must issue an opening revision")?;

        let label_reads = Arc::new(AtomicUsize::new(0));
        let read = query.read;
        let probe_reads = label_reads.clone();
        let started = Instant::now();
        let deadline = started + optional_read::DEADLINE;
        let response = optional_read::project_before(
            query.slot,
            query.database.clone(),
            deadline,
            optional_read::VM_BUDGET,
            move |connection, _| {
                connection.authorizer(Some(move |context: AuthContext<'_>| {
                    if matches!(
                        context.action,
                        AuthAction::Read {
                            table_name: "repertoire_choices",
                            column_name: "example_line",
                        }
                    ) && probe_reads.fetch_add(1, Ordering::Relaxed) == 0
                    {
                        std::thread::sleep(
                            deadline.saturating_duration_since(Instant::now())
                                + Duration::from_millis(25),
                        );
                    }
                    Authorization::Allow
                }));
                read(connection, ())
            },
            move |review, deadline, cancelled| {
                let encoded = optional_read::encode(review, deadline, cancelled)?;
                Ok((encoded, started.elapsed()))
            },
        )
        .await;
        let elapsed = started.elapsed();

        // A timed out disposable read can return before its physical slot has drained.
        let permit =
            tokio::time::timeout(Duration::from_secs(1), query.slot.slot().acquire()).await??;
        drop(permit);
        let recovered: Value = serde_json::from_slice(&query.execute(()).await?)?;
        assert_eq!(
            recovered, baseline,
            "the issued view remains intact in storage"
        );
        let reads = label_reads.load(Ordering::Relaxed);
        let (encoded, projected_elapsed) = match response {
            Ok(output) => output,
            Err(error) => {
                let response = crate::http_result::ApiError(error).into_response();
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), 4096).await?;
                panic!(
                    "valid Current run {run} revision {revision} failed after {elapsed:?}: HTTP {status}, body {}, Catalog name reads {reads}",
                    String::from_utf8_lossy(&body)
                );
            }
        };
        let actual: Value = serde_json::from_slice(&encoded)?;
        assert_eq!(actual["opening"]["run"], run);
        assert_eq!(actual["opening"]["revision"], revision);
        assert!(actual["opening"].get("repertoire_label").is_none());
        assert_eq!(
            reads, 0,
            "Current must not consult optional Catalog name text"
        );
        assert!(
            projected_elapsed < optional_read::DEADLINE,
            "Current encoded after {projected_elapsed:?}"
        );
        Ok(())
    }
}

pub(crate) fn save_mistake(
    writer: Writer,
) -> Command<crate::mistake_notes::SaveMistake, serde_json::Value> {
    Command {
        writer,
        apply: crate::mistake_notes::save_mistake,
    }
}

pub(crate) fn card_action(
    writer: Writer,
) -> Command<crate::study_card_actions::Command, crate::study_card_actions::Receipt> {
    Command {
        writer,
        apply: crate::study_card_actions::apply,
    }
}

pub(crate) fn marked_cards(
    database: PathBuf,
) -> Query<crate::study_card_actions::PageQuery, Vec<crate::study_card_actions::Marked>> {
    Query {
        database,
        slot: optional_read::Reader::MarkedCards,
        read: crate::study_card_actions::list,
    }
}

pub(crate) fn marked_card_detail(
    database: PathBuf,
) -> Query<crate::study_card_actions::DetailQuery, crate::study_card_actions::Detail> {
    Query {
        database,
        slot: optional_read::Reader::MarkedCardDetail,
        read: crate::study_card_actions::detail,
    }
}

pub(crate) fn card_notes(
    database: PathBuf,
) -> Query<crate::study_card_actions::FeedbackQuery, Option<crate::study_card_actions::Detail>> {
    Query {
        database,
        slot: optional_read::Reader::StudyCardNotes,
        read: crate::study_card_actions::feedback,
    }
}

pub(crate) fn replace_tactic(
    writer: Writer,
) -> Command<
    (
        crate::study_card_actions::TacticEditKey,
        crate::study_card_actions::TacticEditChange<crate::tactic_import::Prepared>,
    ),
    crate::study_card_actions::Receipt,
> {
    Command {
        writer,
        apply: crate::study_card_actions::apply_tactic_edit,
    }
}

pub(crate) fn tactic_editor(
    database: PathBuf,
) -> Query<crate::study_card_actions::TacticEditorQuery, crate::study_card_actions::TacticEditor> {
    Query {
        database,
        slot: optional_read::Reader::TacticForEdit,
        read: crate::study_card_actions::tactic_editor,
    }
}

pub(crate) fn mistake(database: PathBuf) -> Query<crate::opening_line::StepQuery, serde_json::Value> {
    Query { database, slot: optional_read::Reader::StudyCardNotes, read: crate::mistake_notes::mistake }
}

pub(crate) fn browse_mistake(database: PathBuf) -> Query<crate::mistake_notes::BrowseMistake, serde_json::Value> {
    Query { database, slot: optional_read::Reader::StudyCardNotes, read: crate::mistake_notes::browse_mistake }
}

pub(crate) fn export_mistake_notes(database: PathBuf) -> Query<crate::repertoire_notes::Scope, Value> {
    Query { database, slot: optional_read::Reader::StudyCardNotes, read: crate::repertoire_notes::export }
}

pub(crate) fn import_mistake_notes(writer: Writer) -> Command<crate::repertoire_notes::Import, Value> {
    Command { writer, apply: crate::repertoire_notes::import }
}

pub(crate) struct NotePreview(PathBuf);

pub(crate) fn preview_mistake_notes(database: PathBuf) -> NotePreview {
    NotePreview(database)
}

impl NotePreview {
    pub(crate) async fn execute(
        &self,
        admission: optional_read::Admission,
        input: crate::repertoire_notes::Preview,
    ) -> anyhow::Result<Vec<u8>> {
        admission.project(
            self.0.clone(),
            optional_read::VM_BUDGET,
            move |db, stopped| crate::repertoire_notes::preview(db, input, stopped),
            optional_read::encode,
        ).await
    }
}

pub(crate) fn card_analysis(
    database: PathBuf,
) -> Query<crate::study_card_actions::AnalysisQuery, serde_json::Value> {
    Query {
        database,
        slot: optional_read::Reader::StudyCardNotes,
        read: crate::study_card_actions::analysis,
    }
}

#[derive(Clone)]
pub(crate) struct TacticEditPreparation(PathBuf);

impl TacticEditPreparation {
    pub(crate) fn new(database: PathBuf) -> Self {
        Self(database)
    }

    pub(crate) fn prepare(
        &self,
        input: crate::study_card_actions::TacticEdit,
        deadline: std::time::Instant,
        stopped: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> anyhow::Result<Result<(
        crate::study_card_actions::TacticEditKey,
        crate::study_card_actions::TacticEditChange<crate::tactic_import::Parsed>,
    ), crate::study_card_actions::Receipt>> {
        use std::time::{Duration, Instant};
        let setup = crate::db::ReadSetup {
            deadline: deadline.min(Instant::now() + Duration::from_secs(2)),
            cancelled: Default::default(),
            steps: Default::default(),
        };
        // The delivery owner folds cancellation, shutdown and expiry into stopped.
        let setup_stopped = stopped.clone();
        let read = crate::db::Database::read_until(&self.0, Duration::ZERO, &setup, move || {
            setup_stopped()
        })?;
        read.progress_handler(1000, Some(move || stopped()));
        let tx = read.unchecked_transaction()?;
        input.prepare(&tx, Some(deadline), Some(cancelled))
    }
}

async fn deliver_correction(
    writer: Writer,
    database: PathBuf,
    input: crate::tactic_correction::Command,
    kind: &'static str,
) -> anyhow::Result<Vec<u8>> {
    let (activity, step) = (input.activity, input.step);
    let dataset = input.dataset.clone();
    let accepted = writer.study(move |db| review::accept_correction(db, input, kind, true)).await?;
    match accepted {
        Acceptance::Fresh(view) => Ok(serde_json::to_vec(&view)?),
        replay => practice::correction(database, dataset, kind, activity, step, replay).await,
    }
}

pub(crate) async fn answer_correction(
    writer: Writer, database: PathBuf, input: crate::tactic_correction::Command,
) -> anyhow::Result<Vec<u8>> {
    deliver_correction(writer, database, input, "answer").await
}

pub(crate) async fn study_correction(
    writer: Writer, database: PathBuf, input: crate::tactic_correction::Command,
) -> anyhow::Result<Vec<u8>> {
    deliver_correction(writer, database, input, "puzzle").await
}

pub(crate) async fn practice_correction(
    writer: Writer, database: PathBuf, input: crate::tactic_correction::Command,
) -> anyhow::Result<Vec<u8>> {
    let (activity, step) = (input.activity, input.step);
    let dataset = input.dataset.clone();
    let accepted = writer.foreground(move |db| review::accept_correction(db, input, "puzzle", false)).await?;
    practice::correction(database, dataset, "puzzle", activity, step, accepted).await
}

#[cfg(test)]
#[test]
fn tactic_edit_interrupts_setup_before_identity_or_parsing() -> anyhow::Result<()> {
    use crate::{
        db,
        study_card_actions::{CardKey, Rejected, TacticEdit},
    };
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    };
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("edit.sqlite3");
    let _db = db::Database::init(&path)?;
    let preparation = TacticEditPreparation::new(path);
    // Invalid identity is a sentinel for crossing the setup boundary. Parsing
    // cannot produce an interruption or mask a missed setup cancellation.
    let input = || TacticEdit {
        dataset: String::new(),
        request: String::new(),
        target: CardKey {
            card: String::new(),
            version: String::new(),
        },
        name: String::new(),
        pgn: String::new(),
    };
    let cancelled = AtomicBool::new(false);
    let control = preparation
        .prepare(
            input(),
            Instant::now() + Duration::from_secs(2),
            Arc::new(|| false),
            &cancelled,
        )
        .err()
        .expect("invalid identity");
    assert!(matches!(
        control.downcast_ref::<Rejected>(),
        Some(Rejected::Invalid)
    ));

    for expire in [false, true] {
        let stop = Arc::new(AtomicBool::new(false));
        let signal = stop.clone();
        let deadline = Instant::now()
            + if expire {
                Duration::from_millis(100)
            } else {
                Duration::from_secs(2)
            };
        db::FIRST_SETUP_STEP.set(Some(Box::new(move || {
            if expire {
                std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
            } else {
                signal.store(true, Ordering::Relaxed);
            }
        })));
        let error = preparation
            .prepare(
                input(),
                deadline,
                Arc::new(move || stop.load(Ordering::Relaxed)),
                &cancelled,
            )
            .err()
            .expect("interrupted setup");
        assert!(db::FIRST_SETUP_STEP.take().is_none());
        assert_eq!(
            error
                .downcast_ref::<rusqlite::Error>()
                .and_then(rusqlite::Error::sqlite_error_code),
            Some(rusqlite::ErrorCode::OperationInterrupted),
            "expire={expire}: {error:#}"
        );
    }
    Ok(())
}
