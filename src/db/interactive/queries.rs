use super::Query;
use crate::{
    book_miss, catalog, db, full_line_store, game_feedback, games, job_store, jobs,
    lichess_catalog, opening_edit, opening_miss, coverage_defaults, opening_playback,
    optional_read::{self, Reader},
    queue, queue_store,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf};

macro_rules! query {
    ($name:ident, $input:ty, $output:ty, $lane:ident, $read:expr) => {
        pub(crate) fn $name(database: PathBuf) -> Query<$input, $output> {
            Query {
                database,
                slot: Reader::$lane,
                read: $read,
            }
        }
    };
}

#[derive(serde::Serialize)]
#[serde(untagged)]
enum RepertoireLinesView {
    Legacy(Vec<catalog::Opening>),
    Scoped(RepertoireLinePages),
}

#[derive(serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum RepertoireLinePages {
    Page {
        rows: Vec<catalog::Opening>,
        disclosure_basis: String,
    },
    Changed,
}

pub(crate) struct RepertoireLines(PathBuf);

pub(crate) fn repertoire_lines(database: PathBuf) -> RepertoireLines {
    RepertoireLines(database)
}

impl RepertoireLines {
    pub(crate) async fn execute(
        &self,
        (id, color, dataset, after, presented_basis): (String, String, String, String, Option<String>),
    ) -> anyhow::Result<Vec<u8>> {
        optional_read::project_before(
            Reader::Openings,
            self.0.clone(),
            Reader::Openings.deadline(),
            optional_read::VM_BUDGET,
            move |db, stopped| {
                let snapshot = db.transaction()?;
                db::check_dataset(&snapshot, &dataset)?;
                let withheld = crate::study_disclosure::withheld_opening_positions(&snapshot)?;
                let disclosure_basis = crate::opening_disclosure::basis(&withheld);
                if !after.is_empty() {
                    match presented_basis.as_deref() {
                        Some(basis) if basis != disclosure_basis => {
                            return Ok(RepertoireLinesView::Scoped(RepertoireLinePages::Changed));
                        }
                        None if !withheld.is_empty() => {
                            return Err(crate::study_disclosure::OpeningAnswerWithheld.into());
                        }
                        _ => {}
                    }
                }
                let check = || {
                    anyhow::ensure!(!stopped(), optional_read::Unavailable);
                    Ok(())
                };
                let check_route = |route: &crate::chess::Route| {
                    crate::chess::route_crosses_positions(route, &withheld, &check)
                };
                if !withheld.is_empty() && !after.is_empty() {
                    // A guessed or withheld ID must not select a range past hidden rows.
                    anyhow::ensure!(
                        match catalog::repertoire_line_route(&snapshot, &id, &color, &after)? {
                            Some(route) => !check_route(&route)?,
                            None => false,
                        },
                        crate::study_disclosure::OpeningAnswerWithheld
                    );
                }
                let page = catalog::repertoire_lines(&snapshot, &id, &color, &after)?;
                for line in &page {
                    anyhow::ensure!(
                        !check_route(&line.route)?,
                        crate::study_disclosure::OpeningAnswerWithheld
                    );
                }
                Ok(match presented_basis {
                    Some(_) => RepertoireLinesView::Scoped(RepertoireLinePages::Page {
                        rows: page,
                        disclosure_basis,
                    }),
                    None => RepertoireLinesView::Legacy(page),
                })
            },
            optional_read::encode,
        )
        .await
    }
}

query!(
    opening_for_edit,
    opening_edit::Locate,
    opening_edit::Located,
    OpeningForEdit,
    crate::study_card_actions::locate_opening
);
query!(
    opening_edit_status,
    crate::opening_reply_job::Lookup,
    crate::opening_reply_job::Status,
    OpeningEditStatus,
    crate::opening_reply_job::status
);
pub(crate) struct Repertoires(PathBuf);

pub(crate) fn repertoires(database: PathBuf) -> Repertoires {
    Repertoires(database)
}

impl Repertoires {
    pub(crate) async fn execute(
        &self,
        selection: catalog::RepertoireSelection,
        dataset: Option<String>,
    ) -> anyhow::Result<Vec<u8>> {
        optional_read::project_before(
            Reader::Repertoires,
            self.0.clone(),
            Reader::Repertoires.deadline(),
            optional_read::VM_BUDGET,
            move |db, _| {
                let Some(expected) = dataset else {
                    return catalog::repertoire_page(db, selection).map(Ok);
                };
                let snapshot = db.transaction()?;
                if let Err(failure) = db::check_dataset(&snapshot, &expected) {
                    let stale = failure.downcast::<db::DatasetMismatch>()?;
                    return Ok(Err(stale));
                }
                catalog::repertoire_page(&snapshot, selection).map(Ok)
            },
            |outcome, deadline, cancelled| optional_read::encode(outcome?, deadline, cancelled),
        )
        .await
    }
}
query!(
    repertoire,
    (String, String, Option<String>),
    Option<catalog::Repertoire>,
    RepertoireChoice,
    |db, (id, color, dataset)| {
        let Some(dataset) = dataset else {
            return catalog::repertoire(db, &id, &color);
        };
        let snapshot = db.transaction()?;
        db::check_dataset(&snapshot, &dataset)?;
        catalog::repertoire(&snapshot, &id, &color)
    }
);
// Miss delivery can replay a retained prefix outside SQLite. Keep the
// reader's original cancellation and deadline checks alive for every ply.
pub(crate) struct MissRead<Input> {
    database: PathBuf,
    lane: Reader,
    read: fn(&rusqlite::Transaction<'_>, Input, &[String], &dyn Fn() -> anyhow::Result<()>) -> anyhow::Result<Value>,
}

impl<Input: Send + 'static> MissRead<Input> {
    pub(crate) async fn execute(&self, input: Input) -> anyhow::Result<Vec<u8>> {
        self.admitted(optional_read::Admission::new(self.lane, self.lane.deadline())?, input).await
    }

    pub(crate) async fn admitted(&self, admission: optional_read::Admission, input: Input) -> anyhow::Result<Vec<u8>> {
        let read = self.read;
        admission.project(self.database.clone(), optional_read::VM_BUDGET, move |db, stopped| {
            let tx = db.transaction()?;
            let withheld = crate::study_disclosure::withheld_opening_positions(&tx)?;
            read(&tx, input, &withheld, &|| {
                anyhow::ensure!(!stopped(), optional_read::Unavailable);
                Ok(())
            })
        }, optional_read::encode).await
    }
}

pub(crate) fn preview_opening_miss(database: PathBuf) -> MissRead<opening_miss::Preview> {
    MissRead { database, lane: Reader::OpeningMissPreview, read: opening_miss::preview_in }
}

pub(crate) fn opening_miss_receipt(database: PathBuf) -> MissRead<(String, String)> {
    MissRead { database, lane: Reader::OpeningMissReceipt,
        read: |tx, (dataset, request), withheld, check| {
            opening_miss::disclosed_receipt(tx, &dataset, &request, withheld, check)
        },
    }
}

query!(
    opening_priority_status,
    (String, i64),
    Value,
    OpeningPriorityStatus,
    |db, (dataset, goal)| opening_miss::status(db, &dataset, goal)
);
query!(
    new_opening_settings,
    (),
    queue::NewOpeningSettings,
    OpeningSettings,
    |db, ()| queue_store::new_opening_settings(db)
);
query!(
    learning_settings,
    (),
    crate::learning_store::Settings,
    OpeningSettings,
    |db, ()| db::Database::with_read_snapshot(db, |tx| crate::learning_store::settings(tx))
);
pub(crate) struct PersonalTactics(PathBuf);

pub(crate) fn tactics(database: PathBuf) -> PersonalTactics {
    PersonalTactics(database)
}

impl PersonalTactics {
    pub(crate) async fn execute(&self, after: String, selected: Option<String>) -> anyhow::Result<Vec<u8>> {
        optional_read::read_until(Reader::Tactics, self.0.clone(), move |db, stopped| {
            let snapshot = db.transaction()?;
            let rows = match selected {
                Some(id) => {
                    anyhow::ensure!(after.is_empty() && id.len() <= 256, "Invalid puzzle selection");
                    catalog::personal_preview(&snapshot, &id)?
                }
                None => catalog::personal_tactics(&snapshot, &after)?,
            };
            if rows.is_empty() {
                return Ok(Vec::new());
            }
            let hidden = crate::study_disclosure::withheld_opening_positions(&snapshot)?;
            let basis = crate::opening_disclosure::basis(&hidden);
            let check = || {
                anyhow::ensure!(!stopped(), optional_read::Unavailable);
                Ok(())
            };
            let mut page = Vec::with_capacity(rows.len());
            for puzzle in rows {
                check()?;
                let mut row = if crate::chess::route_crosses_positions(&puzzle.route, &hidden, &check)? {
                    json!({"id": puzzle.id, "withheld": true})
                } else {
                    serde_json::to_value(puzzle)?
                };
                if !hidden.is_empty() {
                    row["disclosure_basis"] = json!(basis);
                }
                page.push(row);
            }
            Ok(page)
        }).await
    }
}

fn dataset_view(db: &mut rusqlite::Connection, (): ()) -> anyhow::Result<Value> {
    Ok(json!({"dataset":db::dataset(db)?}))
}

pub(crate) struct ApplicationContextReply {
    pub dataset: String,
    pub json: Vec<u8>,
}

pub(crate) struct ApplicationContextQuery {
    database: PathBuf,
}

pub(crate) fn application_context(database: PathBuf) -> ApplicationContextQuery {
    ApplicationContextQuery { database }
}

impl ApplicationContextQuery {
    pub(crate) async fn read(&self) -> anyhow::Result<ApplicationContextReply> {
        let reader = Reader::ApplicationContext;
        optional_read::project_before(
            reader,
            self.database.clone(),
            reader.deadline(),
            optional_read::VM_BUDGET,
            |db, _| db::dataset(db),
            |dataset, deadline, cancelled| {
                let json = optional_read::encode(json!({ "dataset": &dataset }), deadline, cancelled)?;
                Ok(ApplicationContextReply { dataset, json })
            },
        ).await
    }
}

pub(crate) async fn contrast_practice_view(
    database: PathBuf,
    admission: optional_read::Admission,
    input: Value,
) -> anyhow::Result<Vec<u8>> {
    admission
        .project(
            database,
            optional_read::VM_BUDGET,
            move |db, _| {
                let snapshot = db.transaction()?;
                let withheld = crate::study_disclosure::withheld_opening_positions(&snapshot);
                match crate::contrast::practice(&snapshot, input, withheld)? {
                    crate::contrast::Practice::Resume(view) => Ok(view),
                    crate::contrast::Practice::Start(_) => Err(crate::contrast::Conflict.into()),
                }
            },
            optional_read::encode,
        )
        .await
}

query!(capture_context, (), Value, CaptureContext, dataset_view);
query!(
    pack_index,
    (),
    lichess_catalog::Index,
    LichessPacks,
    |db, ()| lichess_catalog::index(db)
);
query!(
    pack_theme,
    (String, i64),
    lichess_catalog::ThemePacks,
    LichessPacks,
    |db, (theme, after)| lichess_catalog::theme(db, &theme, after)
);
query!(
    pack_members,
    (String, i64),
    lichess_catalog::Members,
    LichessMembers,
    |db, (theme, band)| {
        let snapshot = db.transaction()?;
        let mut members = lichess_catalog::members(&snapshot, &theme, band)?;
        for member in &mut members.puzzles {
            member.resume = full_line_store::first_play_pending(&snapshot, &member.puzzle)?;
        }
        Ok(members)
    }
);
query!(
    pack_pending,
    i64,
    Vec<full_line_store::Pending>,
    LichessPlays,
    |db, after| full_line_store::pending(db, after)
);
pub(crate) struct PackResume(pub(crate) PathBuf);

impl PackResume {
    pub(crate) async fn execute(&self, play: i64) -> anyhow::Result<Vec<u8>> {
        optional_read::read_until(Reader::LichessPlays, self.0.clone(), move |db, stopped| {
            let tx = db.transaction()?;
            let view = full_line_store::resume_tactics(&tx, play)?;
            crate::study_disclosure::check_play(&tx, &view, stopped)?;
            Ok(view)
        }).await
    }
}

pub(crate) fn book_miss_status(database: PathBuf) -> MissRead<book_miss::StatusQuery> {
    MissRead { database, lane: Reader::BookMissStatus, read: book_miss::status }
}

query!(book_miss_settings, (), Value, BookMissSettings, |db, ()| {
    book_miss::settings(db)
});
pub(crate) struct GamesArchive(PathBuf);

pub(crate) fn archives(database: PathBuf) -> GamesArchive {
    GamesArchive(database)
}

impl GamesArchive {
    pub(crate) async fn execute(
        &self,
        input: games::ArchiveQuery,
    ) -> anyhow::Result<(String, Option<Vec<u8>>)> {
        optional_read::project_before(
            Reader::GamesArchive,
            self.0.clone(),
            Reader::GamesArchive.deadline(),
            optional_read::VM_BUDGET,
            move |db, _| games::archive(db, input),
            |page, deadline, cancelled| {
                let bytes = page
                    .rows
                    .map(|rows| optional_read::encode(rows, deadline, cancelled))
                    .transpose()?;
                Ok((page.basis, bytes))
            },
        )
        .await
    }
}

pub(crate) struct ReportRead<Input, Output> {
    database: PathBuf,
    lane: Reader,
    read: fn(&rusqlite::Connection, Input) -> anyhow::Result<Output>,
}

impl<Input, Output> ReportRead<Input, Output>
where
    Input: Send + 'static,
    Output: games::report_positions::Report + serde::Serialize + 'static,
{
    pub(crate) async fn execute(&self, input: Input) -> anyhow::Result<Vec<u8>> {
        let read = self.read;
        optional_read::read_until(self.lane, self.database.clone(), move |db, stopped| {
            let snapshot = db.transaction()?;
            let report = read(&snapshot, input)?;
            if report.addresses().next().is_some() {
                let withheld = crate::study_disclosure::withheld_opening_positions(&snapshot)?;
                let affected = games::report_positions::intersects(
                    &snapshot,
                    report.addresses(),
                    &withheld,
                    &|| {
                        anyhow::ensure!(!stopped(), optional_read::Unavailable);
                        Ok(())
                    },
                )?;
                anyhow::ensure!(!affected, crate::opening_disclosure::OpeningAnswerWithheld);
            }
            Ok(report)
        })
        .await
    }
}

pub(crate) fn fork_review(
    database: PathBuf,
) -> ReportRead<games::fork_review::Filter, games::fork_review::Page> {
    ReportRead {
        database,
        lane: Reader::ForkReview,
        read: games::fork_review::browse,
    }
}

pub(crate) fn tactical_opportunities(
    database: PathBuf,
) -> ReportRead<games::trends::Page, games::trends::Opportunities> {
    ReportRead {
        database,
        lane: Reader::TacticalOpportunities,
        read: games::trends::opportunities,
    }
}

pub(crate) fn missed_tactics(
    database: PathBuf,
) -> ReportRead<games::missed_tactics::Query, games::missed_tactics::Page> {
    ReportRead {
        database,
        lane: Reader::MissedTactics,
        read: games::missed_tactics::browse,
    }
}

pub(crate) fn better_captures(
    database: PathBuf,
) -> ReportRead<(String, games::better_captures::Query), games::better_captures::Review> {
    ReportRead {
        database,
        lane: Reader::BetterCaptures,
        read: |db, (id, query)| games::better_captures::read(db, id, query),
    }
}

query!(tactical_trends, games::trends::Query, Value, TacticalTrends, games::trends::browse);
query!(tactical_impact, games::trends::impact::Query, Value, TacticalImpact, games::trends::impact::browse);
query!(
    tactic_scan_status,
    crate::game_pipeline::TacticStatusQuery,
    crate::game_pipeline::TacticStatus,
    TacticScanStatus,
    crate::game_pipeline::tactic_scan_status
);
query!(
    read_game,
    (String, games::ReplayQuery),
    games::Replay,
    GameReplay,
    |db, (id, query)| games::replay(db, &id, query)
);
query!(
    feedback_repertoires,
    (String, game_feedback::ChoicesQuery),
    game_feedback::Choices,
    FeedbackRepertoires,
    |db, (game, query)| game_feedback::choices(db, game, query)
);
query!(
    feedback_view,
    (game_feedback::Pair, game_feedback::ReadQuery),
    game_feedback::View,
    GameFeedback,
    |db, (pair, query)| {
        let tx = db.transaction()?;
        let withheld = crate::study_disclosure::withheld_opening_positions(&tx)?;
        game_feedback::read(&tx, &withheld, pair, query)
    }
);
query!(job_views, (), Vec<jobs::JobView>, GamesStatus, |db, ()| {
    job_store::views(db)
});
query!(settings, (), BTreeMap<String, String>, ProviderSettings, |db, ()| job_store::settings(db));
query!(
    game_sync_settings,
    (),
    job_store::GameSyncSettings,
    GameSyncSettings,
    |db, ()| job_store::game_sync_settings(db)
);
query!(
    coverage_defaults_settings,
    (),
    coverage_defaults::Settings,
    CoverageDefaultsSettings,
    |db, ()| coverage_defaults::read(db)
);

query!(
    opening_playback_settings,
    (),
    opening_playback::Settings,
    OpeningPlaybackSettings,
    |db, ()| opening_playback::read(db)
);

pub(crate) struct CaptureReceipt(PathBuf);

pub(crate) fn capture_receipt(database: PathBuf) -> CaptureReceipt {
    CaptureReceipt(database)
}

impl CaptureReceipt {
    pub(crate) async fn recover(&self, request: String, dataset: String) -> anyhow::Result<Vec<u8>> {
        let deadline = Reader::CaptureReceipt.deadline();
        let (dataset, receipt) = optional_read::project_before(
            Reader::CaptureReceipt,
            self.0.clone(),
            deadline,
            optional_read::VM_BUDGET,
            move |db, _| {
                let tx = db.transaction()?;
                let receipt = crate::tactic_capture::recover(&tx, &dataset, &request)?;
                Ok((dataset, receipt))
            },
            |value, _, _| Ok(value),
        ).await?;
        match receipt {
            Some(reply) => Ok(self.deliver(dataset, reply, deadline).await),
            None => Ok(b"null".to_vec()),
        }
    }

    /// Authorize only the immutable receipt's optional puzzle in a fresh
    /// snapshot. Neither writer nor receipt recovery waits on a Study read
    /// to establish acceptance. A failed projection still settles the journal.
    pub(crate) async fn deliver(&self, dataset: String, receipt: crate::tactic_capture::Receipt, deadline: std::time::Instant) -> Vec<u8> {
        let held = json!({"request":receipt.request, "id":receipt.id, "withheld":true});
        optional_read::project_before(
            Reader::Tactics,
            self.0.clone(),
            deadline.min(Reader::Tactics.deadline()),
            optional_read::VM_BUDGET,
            move |db, stopped| {
                let tx = db.transaction()?;
                anyhow::ensure!(db::dataset(&tx)? == dataset, optional_read::Unavailable);
                let reply = receipt.detail(&tx)?;
                let route: crate::chess::Route = serde::Deserialize::deserialize(&reply["puzzle"]["route"])?;
                let hidden = crate::study_disclosure::withheld_opening_positions(&tx)?;
                let affected = crate::chess::route_crosses_positions(&route, &hidden, &|| {
                    anyhow::ensure!(!stopped(), optional_read::Unavailable);
                    Ok(())
                })?;
                anyhow::ensure!(!affected, crate::study_disclosure::OpeningAnswerWithheld);
                Ok(reply)
            },
            optional_read::encode,
        ).await.unwrap_or_else(|_| held.to_string().into_bytes())
    }
}

query!(random_game_puzzle, crate::game_puzzles::random::Draw, crate::game_puzzles::random::Reply,
       RandomGamePuzzle, crate::game_puzzles::random::draw);
query!(game_puzzle_collection, crate::game_puzzles::Browse, crate::game_puzzles::Page,
       GamePuzzleCollection, crate::game_puzzles::browse);
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GamePuzzleArchiveQuery {
    pub dataset: String,
}

#[derive(serde::Serialize)]
pub(crate) struct GamePuzzleArchiveStatus {
    phase: &'static str,
    revision: i64,
    recent_failed: bool,
    retained_controls: bool,
}

pub(crate) fn game_puzzle_archive_status(
    db: &mut rusqlite::Connection,
    query: GamePuzzleArchiveQuery,
) -> anyhow::Result<GamePuzzleArchiveStatus> {
    use job_store::ArchiveScanPhase;
    let snapshot = db.transaction()?;
    db::check_dataset(&snapshot, &query.dataset)?;
    let scan = job_store::archive_scan_status(&snapshot)?;
    let retained_qualification = !scan.retained_controls
        && crate::capture_publication::simplest::archive_collection_pending(&snapshot)?;
    let phase = if retained_qualification {
        if scan.retained_paused { "paused" } else { "qualifying" }
    } else {
        match scan.phase {
            ArchiveScanPhase::Idle => "idle",
            ArchiveScanPhase::Previous => "previous",
            ArchiveScanPhase::Pausing => "pausing",
            ArchiveScanPhase::Paused => "paused",
            ArchiveScanPhase::Failed => "failed",
            ArchiveScanPhase::Scanning => "scanning",
            ArchiveScanPhase::Scanned => {
                if db::Database::version(&snapshot)? >= db::GAME_MATERIAL_VERDICT_SCHEMA
                    && crate::capture_publication::simplest::archive_shared_pending(&snapshot)?
                {
                    "qualifying"
                } else {
                    "complete"
                }
            }
        }
    };
    Ok(GamePuzzleArchiveStatus {
        phase, revision: scan.revision, recent_failed: scan.recent_failed,
        retained_controls: scan.retained_controls || retained_qualification,
    })
}

query!(game_puzzle_archive, GamePuzzleArchiveQuery, GamePuzzleArchiveStatus,
       GamePuzzleArchive, game_puzzle_archive_status);

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;
    use axum::{ServiceExt, body::Body, http::{Request, StatusCode}};
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::sync::Arc;

    async fn send_request<S>(mut routes: S, request: Request<Body>) -> anyhow::Result<axum::response::Response>
    where
        S: ServiceExt<Request<Body>, Response = axum::response::Response, Error = std::convert::Infallible>,
    {
        Ok(routes.call(request).await?)
    }

    #[tokio::test]
    async fn pack_resume_admits_the_full_interactive_budget() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("resume.sqlite3");
        let _db = crate::Database::init(&path)?;
        // Observe deadline construction and admission, before any queue wait.
        // The addressed play need not exist for admission to run.
        let (start, admission) = optional_read::READ_BUDGET.scope(Default::default(), async {
            let _ = PackResume(path).execute(1).await;
            optional_read::READ_BUDGET.with(|probe| *probe.borrow())
        }).await;
        let (Reader::LichessPlays, now) = start.context("PackResume bypassed reader deadline")?
            else { anyhow::bail!("Wrong deadline owner") };
        let (Reader::LichessPlays, deadline) = admission.context("Missing admission")?
            else { anyhow::bail!("Wrong reader") };
        assert_eq!(deadline - now, std::time::Duration::from_millis(750));
        Ok(())
    }

    #[test]
    fn trend_rechecks_never_reopen_games_review_or_puzzle_collection() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let mut db = crate::Database::init(&root.path().join("status.sqlite3"))?;
        let dataset = db::dataset(&db)?;
        crate::games::test_puzzle_game(&db, "verified", Some("2026.09.01"))?;
        let scan = job_store::start(&mut db, job_store::NewJob::Command(job_store::StartJob {
            provider: "archive".into(), operation: "scan".into(),
        }), &job_store::Admission::Enabled)?;
        assert_eq!(job_store::next(&mut db, None, true)?.context("Scan")?.id, scan);
        let tx = db.transaction()?;
        job_store::start_archive_scan(&tx, scan, "fixture")?;
        tx.execute("UPDATE jobs SET status='done' WHERE id=?1 OR parent_id=?1", [scan])?;
        tx.commit()?;
        let status = |db: &mut rusqlite::Connection| -> anyhow::Result<_> {
            let before = db.total_changes();
            let query = serde_json::from_value(json!({"dataset":dataset}))?;
            let progress = serde_json::to_value(crate::game_pipeline::tactic_scan_status(db,query)?)?;
            let puzzles = game_puzzle_archive_status(db,GamePuzzleArchiveQuery{dataset:dataset.clone()})?;
            assert_eq!(db.total_changes(), before);
            assert!(!puzzles.retained_controls);
            Ok((progress["qualification_pending"].as_bool().context("Missing review status")?, puzzles.phase))
        };
        assert_eq!(status(&mut db)?, (false, "complete"));
        // More than a repair page. Only the worker and Activity own these receipts.
        let tx = db.transaction()?;
        for ply in (0..128).step_by(2) {
            tx.execute("INSERT INTO trend_recheck_stage(game,ply,position_id,played,fen,candidates,legal,scores,cursor)
                VALUES ('verified',?1,'unused','a1a2','unused','{}','[\"a1a2\",\"a1a3\"]','[]',0)",[ply])?;
        }
        for _ in 0..8 {
            assert_eq!(crate::capture_publication::simplest::admit_rechecks(&tx)?.searches, 16);
        }
        tx.commit()?;
        assert_eq!(status(&mut db)?, (false, "complete"));
        db.execute("UPDATE simple_game_tactic_work SET cursor=1",[])?;
        assert_eq!(status(&mut db)?, (false, "complete"));
        for hidden in [false, true] {
            if hidden {
                db.execute("UPDATE simple_game_tactic_work SET cutoff_excluded=1",[])?;
                db.execute("INSERT INTO qualification_repair(game_id,target_excluded) VALUES('verified',0)",[])?;
                assert_eq!(status(&mut db)?, (false, "complete"));
            }
            db.execute("INSERT INTO simple_game_tactic_work(game_id,ply,revision,archive,position_id,played,fen,candidates,legal,cutoff_excluded)
               VALUES('verified',130,2,1,'unused','unused','unused','[]','[]',?1)",[hidden])?;
            assert_eq!(status(&mut db)?, (true, "qualifying"));
            db.execute("DELETE FROM simple_game_tactic_work WHERE revision=2",[])?;
            assert_eq!(status(&mut db)?, (false, "complete"));
        }
        // The repair cursor must still reach a real retained reuse receipt
        // even with more than one repair page of unrelated analytics work.
        db.execute("INSERT INTO simple_game_tactic_work(game_id,ply,revision,archive,position_id,played,fen,candidates,legal,cutoff_excluded,outcome)
            VALUES('verified',132,1,1,'unused','unused','unused','[]','[]',1,'kept')",[])?;
        db.execute("INSERT INTO game_puzzle_reuse_pending(work,archive,cutoff_excluded) VALUES(?1,1,1)",[db.last_insert_rowid()])?;
        let archive = game_puzzle_archive_status(&mut db,GamePuzzleArchiveQuery{dataset})?;
        assert!(archive.retained_controls);
        assert_eq!(archive.phase,"qualifying");
        Ok(())
    }

    #[tokio::test]
    async fn mounted_archive_control_commits_and_replays_when_qualification_status_is_denied() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("archive.sqlite3");
        let mut setup = crate::Database::init(&path)?;
        let dataset = db::dataset(&setup)?;
        crate::games::test_puzzle_game(&setup, "scanned-game", None)?;
        let tx = setup.transaction()?;
        job_store::seed_puzzle_collection(&tx)?;
        tx.execute("UPDATE jobs SET status='done'", [])?;
        tx.execute(
            "INSERT INTO simple_game_tactic_work(game_id,ply,revision,archive,position_id,played,fen,candidates,legal)
             VALUES ('scanned-game',0,1,0,'unused','unused','unused','[]','[]')",
            [],
        )?;
        let shared = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO game_puzzle_reuse_pending(work,archive) VALUES (?1,1)",
            [shared],
        )?;
        tx.commit()?;

        let mut guarded = crate::Database::open(&path)?;
        guarded.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read { table_name: "simple_game_tactic_work" | "game_puzzle_reuse_pending", .. }
                => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        assert!(game_puzzle_archive_status(&mut guarded, GamePuzzleArchiveQuery {
            dataset: dataset.clone(),
        }).is_err(), "The completed Runner lanes must need the denied Tactics fact");

        let writer = crate::writer::Writer::start(guarded, None)?;
        let app = Arc::new(crate::application::Runtime::new(path, writer, None));
        let routes = crate::router(root.path(), 0, app);
        let archive = "/api/tactics/game-puzzles/archive";
        let send = |uri: String, input: Option<Value>| {
            let routes = routes.clone();
            async move {
                let request = Request::builder().uri(uri).header("host", "127.0.0.1:0");
                let request = match input {
                    Some(body) => request.method("POST")
                        .header("content-type", "application/json").body(Body::from(body.to_string()))?,
                    None => request.body(Body::empty())?,
                };
                let reply = send_request(routes, request).await?;
                let status = reply.status();
                let bytes = axum::body::to_bytes(reply.into_body(), 16_384).await?;
                Ok::<_, anyhow::Error>((status, serde_json::from_slice::<Value>(&bytes)?))
            }
        };
        let status = || send(format!("{archive}?dataset={dataset}"), None);
        let control = |revision, paused| send(archive.into(), Some(json!({
            "dataset": dataset, "revision": revision, "paused": paused,
        })));

        let (code, initial) = status().await?;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(initial["phase"], "qualifying");
        assert_eq!(initial["retained_controls"], true);
        assert_eq!(control(0, true).await?, (StatusCode::OK, json!({"revision":1,"paused":true})));
        let paused = status().await?.1;
        assert_eq!(paused["phase"], "paused");
        assert_eq!(paused["retained_controls"], true);

        let resumed = (StatusCode::OK, json!({"revision":2,"paused":false}));
        assert_eq!(control(1, false).await?, resumed);
        assert_eq!(control(1, false).await?, resumed);
        assert_eq!(control(0, true).await?.0, StatusCode::CONFLICT);
        let (_, still_pending) = status().await?;
        assert_eq!(still_pending["revision"], 2);
        assert_eq!(still_pending["phase"], "qualifying");

        setup.execute("UPDATE game_puzzle_reuse_pending SET archive=0 WHERE work=?1", [shared])?;
        let previous = status().await?.1;
        assert_eq!(previous["phase"], "previous");
        assert_eq!(previous["retained_controls"], false);
        setup.execute(
            "INSERT INTO simple_game_tactic_work(game_id,ply,revision,archive,position_id,played,fen,candidates,legal,collection_detector_revision)
             VALUES ('scanned-game',0,9223372036854775807,1,'unused','unused','unused','[]','[]',1)",
            [],
        )?;
        assert_eq!(status().await?.1["phase"], "qualifying");
        setup.execute("UPDATE simple_game_tactic_work SET outcome='rejected' WHERE archive=1", [])?;
        // An unrelated game date repair has no authority to invent retained
        // collection controls or imply material qualification.
        crate::games::test_puzzle_game(&setup,"unrelated-chronology",Some("2026.09.01"))?;
        setup.execute("INSERT INTO qualification_repair(game_id,target_excluded) VALUES ('unrelated-chronology',0)",[])?;
        let previous=status().await?.1;
        assert_eq!(previous["phase"], "previous");
        assert_eq!(previous["retained_controls"],false);
        setup.execute("INSERT INTO simple_game_tactic_work(game_id,ply,revision,archive,review_saved,position_id,played,fen,candidates,legal,collection_detector_revision,cutoff_excluded)
            VALUES('unrelated-chronology',0,9223372036854775807,1,1,'unused','unused','unused','[]','[]',1,1)",[])?;
        let hidden=status().await?.1;
        assert_eq!(hidden["phase"],"qualifying");
        assert_eq!(hidden["retained_controls"],true);
        setup.execute("UPDATE simple_game_tactic_work SET outcome='rejected' WHERE game_id='unrelated-chronology'",[])?;
        setup.execute("INSERT INTO simple_game_tactic_work(game_id,ply,revision,archive,review_saved,position_id,played,fen,candidates,legal,cutoff_excluded,outcome)
            VALUES('unrelated-chronology',0,1,1,0,'unused','unused','unused','[]','[]',1,'kept')",[])?;
        let reuse=setup.last_insert_rowid();
        setup.execute("INSERT INTO game_puzzle_reuse_pending(work,archive,cutoff_excluded) VALUES(?1,1,1)",[reuse])?;
        let hidden_reuse=status().await?.1;
        assert_eq!(hidden_reuse["phase"],"qualifying");
        assert_eq!(hidden_reuse["retained_controls"],true);
        setup.execute("DELETE FROM game_puzzle_reuse_pending WHERE work=?1",[reuse])?;
        assert_eq!(status().await?.1["phase"],"previous");

        let scan = job_store::start(&mut setup, job_store::NewJob::Command(job_store::StartJob {
            provider: "archive".into(), operation: "scan".into(),
        }), &job_store::Admission::Enabled)?;
        assert_eq!(status().await?.1["phase"], "scanning");
        let claimed = job_store::next(&mut setup, None, true)?.context("Current archive scan")?;
        assert_eq!(claimed.id, scan);
        let tx = setup.transaction()?;
        job_store::start_archive_scan(&tx, scan, "fixture")?;
        tx.execute("UPDATE jobs SET status='done' WHERE id=?1 OR parent_id=?1", [scan])?;
        tx.execute(
            "INSERT INTO simple_game_tactic_work(game_id,ply,revision,archive,review_saved,position_id,played,fen,candidates,legal,cutoff_excluded)
             VALUES ('unrelated-chronology',0,?1,1,0,'unused','unused','unused','[]','[]',1)",
            [crate::scanner::SHARED_MATERIAL_VERSION],
        )?;
        tx.commit()?;
        assert!(crate::capture_publication::simplest::review_pending(&setup)?);
        let current = status().await?.1;
        assert_eq!(current["phase"], "qualifying");
        assert_eq!(current["retained_controls"], false);
        setup.execute("UPDATE simple_game_tactic_work SET outcome='rejected' WHERE archive=1", [])?;
        assert_eq!(status().await?.1["phase"], "complete");
        Ok(())
    }
}

// The nightly task checks both owners against one snapshot before scheduling.
pub(crate) fn nightly_gaps(
    path: PathBuf, stop: tokio::sync::watch::Receiver<bool>, limit: std::time::Instant,
) -> anyhow::Result<Option<(String, String)>> {
    use std::time::{Duration, Instant};
    let stopped = move || *stop.borrow() || Instant::now() >= limit;
    let setup = db::ReadSetup {
        deadline: limit,
        cancelled: Default::default(),
        steps: Default::default(),
    };
    let db = db::Database::read_until(&path, Duration::ZERO, &setup, stopped.clone())?;
    let mut steps = 0;
    let interrupted = stopped.clone();
    db.progress_handler(100, Some(move || {
        steps += 100;
        steps >= 32_768 || interrupted()
    }));
    let day = crate::daily_store::day_at(chrono::Utc::now().timestamp())?;
    let ready = nightly_gap_request(&db, day)?;
    anyhow::ensure!(!stopped(), crate::optional_read::Unavailable);
    Ok::<_, anyhow::Error>(ready)
}

pub(crate) fn nightly_gap_request(db: &rusqlite::Connection, day: String) -> anyhow::Result<Option<(String, String)>> {
    let tx = db.unchecked_transaction()?;
    if !crate::coverage::priority::nightly_due(&tx, &day)?
        || !crate::daily_store::order_published_for_day(&tx, &day)? {
        return Ok(None);
    }
    Ok(Some((crate::db::dataset(&tx)?, day)))
}
