use super::{Command, Writer};
use crate::{
    OpeningDestination, apply_opening, apply_puzzle, book_miss, catalog, db, full_line, job_store,
    lichess_play, opening_miss, opening_playback, queue, queue_store, review, tactic_capture,
    tactic_import,
};
use anyhow::Result;
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path};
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

pub(crate) struct OpeningSave {
    pub(crate) plan: catalog::OpeningPlan,
    pub(crate) destination: Option<OpeningDestination>,
    pub(crate) source: Option<String>,
}

command!(save_opening, OpeningSave, Value, |db, input| {
    let id = apply_opening(
        db,
        &input.plan,
        input.destination.as_ref(),
        input.source.as_deref(),
        true,
    )?;
    Ok(json!({"id":id}))
});

pub(crate) fn prepare_opening_miss(
    database: &Path,
    input: opening_miss::Command,
) -> Result<opening_miss::Prepared> {
    input.prepare(&mut db::Database::read(database)?)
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
        let puzzle = apply_puzzle(db, &prepared)?;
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
