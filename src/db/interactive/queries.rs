use super::Query;
use crate::{
    book_miss, catalog, db, full_line_store, game_feedback, games, job_store, jobs,
    lichess_catalog, opening_edit, opening_miss, opening_playback,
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
query!(
    preview_opening_miss,
    opening_miss::Preview,
    Value,
    OpeningMissPreview,
    opening_miss::preview
);
query!(
    opening_miss_receipt,
    (String, String),
    Value,
    OpeningMissReceipt,
    |db, (dataset, request)| opening_miss::receipt(db, &dataset, &request)
);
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
    tactics,
    String,
    Vec<catalog::Tactic>,
    Tactics,
    |db, after| catalog::tactics(db, &after)
);
fn dataset_view(db: &mut rusqlite::Connection, (): ()) -> anyhow::Result<Value> {
    Ok(json!({"dataset":db::dataset(db)?}))
}

query!(
    application_context,
    (),
    Value,
    ApplicationContext,
    dataset_view
);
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
    |db, (theme, band)| lichess_catalog::members(db, &theme, band)
);
query!(
    pack_pending,
    i64,
    Vec<full_line_store::Pending>,
    LichessPlays,
    |db, after| full_line_store::pending(db, after)
);
query!(
    pack_resume,
    i64,
    crate::study::FullLineView,
    LichessPlays,
    |db, play| full_line_store::resume_tactics(db, play)
);
query!(
    book_miss_status,
    book_miss::StatusQuery,
    Value,
    BookMissStatus,
    |db, input| book_miss::status(db, input)
);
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
query!(
    fork_review,
    games::fork_review::Filter,
    games::fork_review::Page,
    ForkReview,
    games::fork_review::browse
);
query!(
    missed_tactics,
    games::missed_tactics::Query,
    games::missed_tactics::Page,
    MissedTactics,
    games::missed_tactics::browse
);
query!(
    tactic_scan_status,
    crate::game_pipeline::TacticStatusQuery,
    crate::game_pipeline::TacticStatus,
    TacticScanStatus,
    crate::game_pipeline::tactic_scan_status
);
query!(
    better_captures,
    (String, games::better_captures::Query),
    games::better_captures::Review,
    BetterCaptures,
    |db, (id, query)| games::better_captures::read(db, id, query)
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
    |db, (pair, query)| game_feedback::read(db, pair, query)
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
    opening_playback_settings,
    (),
    opening_playback::Settings,
    OpeningPlaybackSettings,
    |db, ()| opening_playback::read(db)
);

query!(
    capture_receipt,
    (String, String),
    Option<Value>,
    CaptureReceipt,
    |db, (request, dataset)| crate::tactic_capture::recover(db, &dataset, &request)
);

query!(game_puzzle_collection, crate::game_puzzles::Browse, crate::game_puzzles::Page,
       GamePuzzleCollection, crate::game_puzzles::browse);
query!(game_puzzle_archive, job_store::PuzzleArchiveQuery, job_store::PuzzleArchiveStatus,
       GamePuzzleArchive, job_store::puzzle_archive_status);

query!(personal_tactics, String, Vec<catalog::Tactic>, Tactics,
       |db, after| catalog::personal_tactics(db, &after));
