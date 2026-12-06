use super::{Command, Writer};
use crate::{
    book_miss, catalog, db, full_line, game_feedback, job_store, jobs, lichess_play, opening_miss,
    opening_playback, queue, queue_store, review, tactic_capture, tactic_import, uploads,
};
use anyhow::Result;
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf};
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
    pack_start,
    lichess_play::Start,
    full_line::View,
    lichess_play::start
);
command!(
    pack_move,
    full_line::Move,
    full_line::MoveReply,
    |db, input| review::move_full_line(
        db,
        input,
        review::FullLineSurface::Tactics {
            first_card: lichess_play::first_card
        }
    )
);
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
    save_opening_playback_settings,
    opening_playback::Settings,
    opening_playback::Settings,
    |db, settings| opening_playback::save(db, settings)
);

#[derive(Clone)]
pub(crate) struct EditOpeningPreparation(PathBuf);

impl EditOpeningPreparation {
    pub(crate) fn new(database: PathBuf) -> Self {
        Self(database)
    }
    pub(crate) fn execute(
        &self,
        input: crate::opening_edit::Edit,
    ) -> Result<crate::opening_edit::RouteEditDelivery> {
        input.prepare_or_replay(&db::Database::read(&self.0)?)
    }
    pub(crate) fn replay_predecessor(&self, input: crate::opening_edit::Edit) -> Result<Value> {
        input.replay_predecessor(&db::Database::read(&self.0)?)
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
    let (result, accepted) = catalog::rename_repertoire_in(&tx, input)?;
    if let Some(name) = accepted {
        crate::opening_line::refresh_issued_repertoire_label(
            &tx,
            &name.repertoire,
            &name.color,
            &name.name,
        )?;
    }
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
            input.destination.as_ref(),
            input.source.as_deref(),
            input.dataset.as_deref(),
            input.identity.as_ref(),
            true,
        )
    }
);

#[derive(Clone)]
pub(crate) struct OpeningMissPreparation(PathBuf);

impl OpeningMissPreparation {
    pub(crate) fn new(database: PathBuf) -> Self {
        Self(database)
    }

    pub(crate) fn execute(&self, input: opening_miss::Command) -> Result<opening_miss::Prepared> {
        input.prepare(&mut db::Database::read(&self.0)?)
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

pub(crate) struct Capture {
    pub(crate) key: tactic_capture::Key,
    pub(crate) puzzle: tactic_import::Prepared,
    pub(crate) permit: Option<SemaphorePermit<'static>>,
}

command!(capture, Capture, Value, |db, capture| {
    let Capture {
        key,
        puzzle,
        permit: _permit,
    } = capture;
    key.apply(db, &puzzle)
});

#[derive(Clone)]
pub(crate) struct CaptureReceipts(PathBuf);

impl CaptureReceipts {
    pub(crate) fn new(database: PathBuf) -> Self {
        Self(database)
    }

    pub(crate) fn delivered(&self, key: &tactic_capture::Key) -> Result<Option<Value>> {
        key.delivered(&self.0)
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
    (String, uploads::Staged, jobs::Admission),
    Value,
    |db, (username, staged, admission)| {
        let file = staged.id().to_owned();
        let id = job_store::start(db, jobs::NewJob::Upload { username, file }, &admission)?;
        Ok(json!({"id":id}))
    }
);

command!(retry_job, (i64, jobs::Admission), Value, |db,
                                                    (
    id,
    admission,
)| {
    admission.check()?;
    job_store::retry(db, id)?;
    Ok(json!({"id":id}))
});
