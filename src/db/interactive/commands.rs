use super::{Command, Writer, practice};
use crate::{
    book_miss, catalog, db, full_line, game_feedback, job_store, jobs, lichess_play, opening_miss,
    coverage_defaults, opening_playback, queue, queue_store, review, tactic_capture, tactic_import, uploads,
};
use anyhow::Result;
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::{Path, PathBuf}, sync::Arc, time::Duration};
use tokio::sync::SemaphorePermit;

macro_rules! command {
    ($name:ident, $input:ty, $output:ty, $apply:expr) => {
        pub(crate) fn $name(writer: Writer) -> Command<$input, $output> {
            Command {
                writer,
                apply: $apply,
            }
        }
    };
}

command!(cancel_opening_priority, (String, i64), Value, |db,
                                                         (
    dataset,
    goal,
)| {
    opening_miss::cancel(db, &dataset, goal)
});
command!(
    save_new_opening_settings,
    queue::UpdateNewOpeningSettings,
    queue::NewOpeningSettings,
    |db, input| queue_store::save_new_opening_settings(db, input)
);
command!(
    save_learning_settings,
    crate::learning_store::Settings,
    crate::learning_store::Settings,
    |db, input| {
        let deadline = std::time::Instant::now() + crate::learning_store::LIVE_BUDGET;
        crate::writer::bounded_transaction(db, deadline, |tx| {
            let (saved, changed) = crate::learning_store::save(tx, input, deadline)?;
            if changed { queue_store::review_schedule_changed(tx)?; }
            Ok(saved)
        })
    }
);
pub(crate) async fn pack_start(writer: Writer, database: PathBuf, input: lichess_play::Start) -> Result<Vec<u8>> {
    let request = input.request().to_owned();
    let dataset = input.dataset().to_owned();
    let play = writer.foreground(move |db| lichess_play::accept_start(db, input)).await?;
    practice::start(database, dataset, request, play).await
}

pub(crate) async fn pack_move(writer: Writer, database: PathBuf, input: full_line::Move) -> Result<Vec<u8>> {
    let (play, step) = (input.play, input.step);
    let dataset = input.dataset.clone();
    let accepted = writer.foreground(move |db| review::accept_move(
        db, input, review::FullLineSurface::Tactics { first_card: lichess_play::first_card },
        chrono::Utc::now().timestamp(),
    )).await?;
    practice::movement(database, dataset, play, step, accepted).await
}

command!(
    prepare_book_misses,
    book_miss::RunCommand,
    Value,
    book_miss::prepare
);
command!(
    apply_book_misses,
    book_miss::RunCommand,
    Value,
    book_miss::apply
);
command!(
    save_book_miss_settings,
    book_miss::SettingsCommand,
    Value,
    book_miss::save_settings
);
command!(save_settings, BTreeMap<String, String>, BTreeMap<String, String>, |db, names| { job_store::save_settings(db, names)?; job_store::settings(db) });
command!(
    save_game_sync_settings,
    job_store::GameSyncSettings,
    job_store::GameSyncSettings,
    |db, settings| job_store::save_game_sync_settings(db, settings)
);
command!(
    save_coverage_defaults_settings,
    coverage_defaults::Change,
    coverage_defaults::Settings,
    |db, settings| coverage_defaults::save(db, settings)
);

command!(
    save_opening_playback_settings,
    opening_playback::Settings,
    opening_playback::Settings,
    |db, settings| opening_playback::save(db, settings)
);

fn preparation_reader(
    path: &Path,
    stopped: Arc<dyn Fn() -> bool + Send + Sync>,
) -> Result<rusqlite::Connection> {
    let connection = db::Database::read_with_busy_timeout(path, Duration::ZERO)?;
    connection.progress_handler(1000, Some(move || stopped()));
    Ok(connection)
}

#[derive(Clone)]
pub(crate) struct EditOpeningPreparation(PathBuf);

impl EditOpeningPreparation {
    pub(crate) fn new(database: PathBuf) -> Self {
        Self(database)
    }
    pub(crate) fn execute(
        &self,
        input: crate::opening_edit::Edit,
        stopped: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<crate::opening_edit::RouteEditDelivery> {
        input.prepare_or_replay(&preparation_reader(&self.0, stopped.clone())?, &*stopped)
    }
    pub(crate) fn trim(
        &self, input: crate::opening_edit::Edit,
        stopped: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<crate::opening_edit::RouteEditDelivery> {
        input.prepare_or_replay_trim(&preparation_reader(&self.0, stopped.clone())?, &*stopped)
    }
    pub(crate) fn replay_predecessor(
        &self,
        input: crate::opening_edit::Edit,
        stopped: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<Value> {
        input.replay_predecessor(&preparation_reader(&self.0, stopped)?)
    }
}

command!(
    edit_opening,
    crate::opening_edit::Prepared,
    Value,
    crate::opening_edit::apply
);

command!(
    replace_opening_reply,
    (crate::opening_reply_job::ReplyCommand, bool),
    crate::opening_reply_job::Submission,
    |db, (input, available)| crate::opening_reply_job::submit(db, input, available)
);

pub(crate) struct OpeningSave {
    pub(crate) plan: catalog::OpeningPlan,
    pub(crate) variations: Vec<catalog::OpeningPlan>,
    pub(crate) positions: Vec<String>,
    pub(crate) dataset: Option<String>,
    pub(crate) identity: Option<super::opening_authoring::SaveIdentity>,
    pub(crate) destination: Option<catalog::OpeningDestination>,
    pub(crate) source: Option<String>,
}

command!(
    rename_repertoire,
    (String, String, catalog::RenameRepertoire),
    catalog::RenameResult,
    apply_repertoire_rename
);

pub(crate) fn apply_repertoire_rename(
    db: &mut rusqlite::Connection,
    input: (String, String, catalog::RenameRepertoire),
) -> Result<catalog::RenameResult> {
    let tx = db.transaction()?;
    let result = catalog::rename_repertoire_in(&tx, input)?;
    tx.commit()?;
    Ok(result)
}

command!(
    save_opening,
    OpeningSave,
    catalog::SavedOpening,
    |db, input| {
        super::opening_authoring::apply_in_destination(
            db,
            &input.plan,
            &input.variations,
            input.destination.as_ref(),
            input.source.as_deref(),
            input.dataset.as_deref(),
            input.identity.as_ref(),
            Some(&input.positions),
        )
    }
);

#[derive(Clone)]
pub(crate) struct OpeningMissPreparation(PathBuf);

impl OpeningMissPreparation {
    pub(crate) fn new(database: PathBuf) -> Self {
        Self(database)
    }

    pub(crate) fn execute(
        &self,
        input: opening_miss::Command,
        stopped: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<opening_miss::Prepared> {
        input.prepare(&mut preparation_reader(&self.0, stopped)?)
    }
}

command!(
    apply_opening_miss,
    Box<opening_miss::Apply>,
    Value,
    |db, input| input.accept(db)
);

command!(
    save_tactic,
    tactic_import::Prepared,
    Value,
    |db, prepared| {
        let puzzle = tactic_import::apply_authored(db, &prepared)?;
        Ok(json!({"id":puzzle.id,"puzzle":puzzle}))
    }
);

pub(crate) enum CapturePlacement {
    Backlog,
    Next,
}

pub(crate) struct Capture {
    pub(crate) key: tactic_capture::Key,
    pub(crate) puzzle: tactic_import::Prepared,
    pub(crate) placement: CapturePlacement,
    pub(crate) permit: Option<SemaphorePermit<'static>>,
}

command!(capture, Capture, tactic_capture::Receipt, |db, capture| {
    let Capture {
        key,
        puzzle,
        placement,
        permit: _permit,
    } = capture;
    key.apply_with(db, &puzzle, |tx, card| {
        if matches!(placement, CapturePlacement::Next) {
            crate::queue_store::prepend_capture(tx, card, chrono::Utc::now().timestamp())?;
        }
        Ok(())
    })
});

#[derive(Clone)]
pub(crate) struct CaptureReceipts(PathBuf);

impl CaptureReceipts {
    pub(crate) fn new(database: PathBuf) -> Self {
        Self(database)
    }

    pub(crate) fn delivered_until(
        &self,
        key: &tactic_capture::Key,
        stopped: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<Option<tactic_capture::Receipt>> {
        key.receipt(&preparation_reader(&self.0, stopped)?)
    }
}

command!(
    request_feedback,
    (game_feedback::Pair, game_feedback::Request, jobs::Admission),
    game_feedback::Status,
    |db, (pair, input, admission)| game_feedback::request(db, pair, input, &admission)
);

command!(start_job, (jobs::StartJob, jobs::Admission), Value, |db,
                                                               (
    input,
    admission,
)| {
    let id = job_store::start(db, jobs::NewJob::Command(input), &admission)?;
    Ok(json!({"id":id}))
});

command!(
    upload_games,
    (job_store::UploadIdentity, uploads::Staged, jobs::Admission),
    Value,
    |db, (identity, staged, admission)| {
        Ok(serde_json::to_value(job_store::accept_upload(
            db, &identity, staged.id(), &admission,
        )?)?)
    }
);

#[derive(Clone)]
pub(crate) struct GameUploadReceipts(PathBuf);

impl GameUploadReceipts {
    pub(crate) fn new(database: PathBuf) -> Self {
        Self(database)
    }

    pub(crate) fn replay(
        &self,
        identity: &job_store::UploadIdentity,
        stopped: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<Option<Value>> {
        let db = preparation_reader(&self.0, stopped)?;
        let snapshot = db.unchecked_transaction()?;
        identity.receipt(&snapshot)?.map(serde_json::to_value).transpose().map_err(Into::into)
    }

    pub(crate) fn confirm_rejection(
        &self,
        rejection: job_store::InvalidUploadPayload,
        stopped: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<job_store::ConfirmedUploadRejection> {
        let db = preparation_reader(&self.0, stopped)?;
        let snapshot = db.unchecked_transaction()?;
        rejection.confirm(&snapshot)
    }
}

command!(retry_job, (i64, jobs::Admission), Value, |db,
                                                    (
    id,
    admission,
)| {
    admission.check()?;
    job_store::retry(db, id)?;
    Ok(json!({"id":id}))
});

pub(crate) async fn game_puzzle_start(writer: Writer, database: PathBuf, input: crate::game_puzzles::Start) -> Result<Vec<u8>> {
    let request = input.request().to_owned();
    let dataset = input.dataset().to_owned();
    let play = writer.foreground(move |db| crate::game_puzzles::accept_start(db, input)).await?;
    practice::start(database, dataset, request, play).await
}
command!(game_puzzle_archive, job_store::PuzzleArchiveControl, job_store::PuzzleArchiveReceipt, job_store::puzzle_archive_control);
