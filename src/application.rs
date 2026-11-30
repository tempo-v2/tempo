//! Named application operations for the HTTP routes. Connection and writer
//! handles stay in application composition and the persistence owners.
use super::{
    ApiError, ApiResult, GamesUpload, PackCursor, Page, RepertoirePage, SaveOpening, ViewResult,
    apply_opening, apply_puzzle, prepare,
};
use crate::{
    book_miss, catalog, daily_store, db, full_line, full_line_store, game_feedback, games,
    job_store, jobs, lichess_catalog, lichess_play, opening_engine, opening_miss, opening_playback,
    optional_read, queue, queue_store, review, study, study_store, tactic_capture, tactic_import,
    tactic_worker_socket, uploads, writer,
};
use anyhow::Result;
use axum::{Json, extract::FromRef, response::IntoResponse};
use rusqlite::Connection;
use serde::Serialize;
use serde_json::json;
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use study_store::interactive as study_storage;
use tokio::sync::Semaphore;

static LICHESS_CAPTURE: Semaphore = Semaphore::const_new(1);

pub(super) type App = Arc<Runtime>;
pub(super) struct Runtime {
    database: PathBuf,
    opening_engine: Option<opening_engine::Endpoint>,
    shutdown: tokio::sync::watch::Sender<bool>,
    writer: writer::Writer,
    staging: uploads::Staging,
    content_preparation: Arc<Semaphore>,
    approved_edits_available: bool,
    games_upload_staging: Arc<Semaphore>,
    games_pgn_receive: Arc<Semaphore>,
    tactics_pgn_receive: Arc<Semaphore>,
}

impl Runtime {
    pub(super) fn new(
        database: PathBuf,
        writer: writer::Writer,
        staging: uploads::Staging,
    ) -> Self {
        Self {
            database,
            opening_engine: None,
            shutdown: tokio::sync::watch::channel(false).0,
            writer,
            staging,
            content_preparation: Arc::new(Semaphore::new(2)),
            approved_edits_available: false,
            games_upload_staging: Arc::new(Semaphore::new(2)),
            games_pgn_receive: Arc::new(Semaphore::new(1)),
            tactics_pgn_receive: Arc::new(Semaphore::new(1)),
        }
    }

    pub(super) fn with_approved_edits(mut self, available: bool) -> Self {
        self.approved_edits_available = available;
        self
    }

    pub(super) fn with_workers(mut self, shutdown: tokio::sync::watch::Sender<bool>) -> Self {
        self.shutdown = shutdown;
        match tactic_worker_socket::start(&self.database, self.writer.clone()) {
            Ok(owner) => {
                self.opening_engine = Some(opening_engine::Endpoint::new(&self.database, owner));
            }
            Err(error) => eprintln!("Tactic worker handoff unavailable: {error:#}"),
        }
        self
    }

    pub(super) fn games_pgn_receive(&self) -> Arc<Semaphore> {
        self.games_pgn_receive.clone()
    }

    pub(super) fn tactics_pgn_receive(&self) -> Arc<Semaphore> {
        self.tactics_pgn_receive.clone()
    }

    #[cfg(test)]
    pub(super) fn test_writer(&self) -> &writer::Writer {
        &self.writer
    }

    #[cfg(test)]
    pub(super) fn test_content_slots(&self) -> Arc<Semaphore> {
        self.content_preparation.clone()
    }

    #[cfg(test)]
    pub(super) fn test_upload_slots(&self) -> Arc<Semaphore> {
        self.games_upload_staging.clone()
    }
}

pub(super) async fn accept<T: Serialize + Send + 'static>(
    writer: &writer::Writer,
    apply: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
) -> ApiResult {
    let reply = writer.submit(false, apply).map_err(ApiError)?;
    let value = reply.wait().await.map_err(ApiError)?;
    command_json(value)
}

fn command_json(value: impl Serialize) -> ApiResult {
    Ok(Json(
        serde_json::to_value(value).map_err(|error| ApiError(error.into()))?,
    ))
}

pub(super) async fn read_view<T: Serialize + 'static>(
    database: PathBuf,
    reader: optional_read::Reader,
    work: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
) -> ViewResult {
    let bytes = optional_read::read(reader, database, work)
        .await
        .map_err(ApiError)?;
    Ok(json_view(bytes))
}

fn json_view(bytes: Vec<u8>) -> axum::response::Response {
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        bytes,
    )
        .into_response()
}

// Each extractor constructs exactly the resources used by one route. The
// transport module can invoke the operation through its typed method.
macro_rules! operation_state {
    ($name:ident { $($field:ident: $kind:ty),+ $(,)? }) => {
        pub(super) struct $name {
            $($field: $kind),+
        }

        impl FromRef<App> for $name {
            fn from_ref(app: &App) -> Self {
                Self { $($field: app.$field.clone()),+ }
            }
        }
    };
}

// These operations have existing persistence owners. Keep their resources
// private and expose only the selected owner operation to the HTTP route.
macro_rules! owned_operation {
    ($name:ident { $($field:ident: $resource:ty),+ }, $call:path,
        ($($arg:ident: $kind:ty),*) -> $reply:ty) => {
        operation_state!($name { $($field: $resource),+ });

        impl $name {
            pub(super) async fn call(self, $($arg: $kind),*) -> $reply {
                $call($(self.$field),+, $($arg),*).await
            }
        }
    };
}

operation_state!(Openings { database: PathBuf });

impl Openings {
    pub(super) async fn openings(&self, q: Page) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::Openings,
            move |c| catalog::openings(c, &q.after),
        )
        .await
    }
}

operation_state!(Repertoires { database: PathBuf });

impl Repertoires {
    pub(super) async fn repertoires(&self, page: RepertoirePage) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::Repertoires,
            move |c| catalog::repertoires(c, &page.after, &page.color),
        )
        .await
    }
}

operation_state!(Repertoire { database: PathBuf });

impl Repertoire {
    pub(super) async fn repertoire(&self, id: String, color: String) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::RepertoireChoice,
            move |c| catalog::repertoire(c, &id, &color),
        )
        .await
    }
}

operation_state!(SaveOpeningOperation { writer: writer::Writer, content_preparation: Arc<Semaphore> });

impl SaveOpeningOperation {
    pub(super) async fn save_opening(&self, input: SaveOpening) -> ApiResult {
        let plan = prepare(
            &self.content_preparation,
            || ApiError(writer::Unavailable.into()),
            move || catalog::prepare_opening(&input.opening),
        )
        .await?;
        accept(&self.writer, move |c| {
            let id = apply_opening(
                c,
                &plan,
                input.destination.as_ref(),
                input.source_opening.as_deref(),
                true,
            )?;
            Ok(json!({"id":id}))
        })
        .await
    }
}

operation_state!(PreviewOpeningMiss { database: PathBuf });

impl PreviewOpeningMiss {
    pub(super) async fn preview_opening_miss(&self, input: opening_miss::Preview) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::OpeningMissPreview,
            |db| opening_miss::preview(db, input),
        )
        .await
    }
}

operation_state!(AcceptOpeningMiss { database: PathBuf, writer: writer::Writer, content_preparation: Arc<Semaphore> });

impl AcceptOpeningMiss {
    pub(super) async fn accept_opening_miss(&self, command: opening_miss::Command) -> ApiResult {
        let database = self.database.clone();
        let prepared = prepare(
            &self.content_preparation,
            || ApiError(writer::Unavailable.into()),
            move || command.prepare(&mut db::Database::read(&database)?),
        )
        .await?;
        match prepared {
            opening_miss::Prepared::Replay(value) => Ok(Json(value)),
            opening_miss::Prepared::Apply(apply) => {
                accept(&self.writer, move |db| apply.accept(db)).await
            }
        }
    }
}

operation_state!(OpeningMissReceipt { database: PathBuf });

impl OpeningMissReceipt {
    pub(super) async fn opening_miss_receipt(
        &self,
        request: String,
        query: opening_miss::DatasetQuery,
    ) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::OpeningMissReceipt,
            move |db| opening_miss::receipt(db, &query.dataset, &request),
        )
        .await
    }
}

operation_state!(OpeningPriorityStatus { database: PathBuf });

impl OpeningPriorityStatus {
    pub(super) async fn opening_priority_status(
        &self,
        goal: i64,
        query: opening_miss::DatasetQuery,
    ) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::OpeningPriorityStatus,
            move |db| opening_miss::status(db, &query.dataset, goal),
        )
        .await
    }
}

operation_state!(CancelOpeningPriority {
    writer: writer::Writer
});

impl CancelOpeningPriority {
    pub(super) async fn cancel_opening_priority(
        &self,
        goal: i64,
        query: opening_miss::DatasetQuery,
    ) -> ApiResult {
        accept(&self.writer, move |db| {
            opening_miss::cancel(db, &query.dataset, goal)
        })
        .await
    }
}

operation_state!(NewOpeningSettings { database: PathBuf });

impl NewOpeningSettings {
    pub(super) async fn new_opening_settings(&self) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::OpeningSettings,
            |c| queue_store::new_opening_settings(c),
        )
        .await
    }
}

operation_state!(SaveNewOpeningSettings {
    writer: writer::Writer
});

impl SaveNewOpeningSettings {
    pub(super) async fn save_new_opening_settings(
        &self,
        input: queue::UpdateNewOpeningSettings,
    ) -> ApiResult {
        accept(&self.writer, |c| {
            queue_store::save_new_opening_settings(c, input)
        })
        .await
    }
}

operation_state!(Tactics { database: PathBuf });

impl Tactics {
    pub(super) async fn tactics(&self, q: Page) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::Tactics,
            move |c| catalog::tactics(c, &q.after),
        )
        .await
    }
}

operation_state!(SaveTactic { writer: writer::Writer, content_preparation: Arc<Semaphore> });

impl SaveTactic {
    pub(super) async fn save_tactic(&self, input: tactic_import::Input) -> ApiResult {
        let prepared = prepare(
            &self.content_preparation,
            || ApiError(writer::Unavailable.into()),
            move || tactic_import::prepare_authored(input),
        )
        .await?;
        accept(&self.writer, move |c| {
            let puzzle = apply_puzzle(c, &prepared)?;
            Ok(json!({"id":puzzle.id,"puzzle":puzzle}))
        })
        .await
    }
}

operation_state!(CaptureContext { database: PathBuf });

impl CaptureContext {
    pub(super) async fn capture_context(&self) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::CaptureContext,
            |db| Ok(json!({"dataset":db::dataset(db)?})),
        )
        .await
    }
}

operation_state!(SavePgnCapture { database: PathBuf, writer: writer::Writer, content_preparation: Arc<Semaphore> });

impl SavePgnCapture {
    pub(super) async fn save_pgn_capture(
        &self,
        command: tactic_capture::Command<tactic_import::Input>,
    ) -> ApiResult {
        let database = self.database.clone();
        let prepared = prepare(
            &self.content_preparation,
            || ApiError(writer::Unavailable.into()),
            move || {
                let key = command.key("capture-pgn-v1")?;
                if let Some(reply) = key.delivered(&database)? {
                    return Ok(Err(reply));
                }
                let puzzle = tactic_import::prepare(command.input)
                    .map_err(|error| tactic_capture::Rejected::Invalid(error.to_string()))?;
                Ok(Ok((key, puzzle)))
            },
        )
        .await?;
        match prepared {
            Ok((key, puzzle)) => accept(&self.writer, move |db| key.apply(db, &puzzle)).await,
            Err(reply) => Ok(Json(reply)),
        }
    }
}

operation_state!(SaveLichessCapture { database: PathBuf, writer: writer::Writer, content_preparation: Arc<Semaphore> });

impl SaveLichessCapture {
    pub(super) async fn save_lichess_capture(
        &self,
        command: tactic_capture::Command<tactic_capture::LichessInput>,
    ) -> ApiResult {
        let permit = LICHESS_CAPTURE
            .try_acquire()
            .map_err(|_| ApiError(writer::Unavailable.into()))?;
        let deadline = Instant::now() + tactic_capture::LOOKUP_DEADLINE;
        let key = command.key("capture-lichess-id-v1").map_err(ApiError)?;
        let database = self.database.clone();
        let (key, reply) = prepare(
            &self.content_preparation,
            || ApiError(writer::Unavailable.into()),
            move || {
                let reply = key.delivered(&database)?;
                Ok((key, reply))
            },
        )
        .await?;
        if let Some(reply) = reply {
            return Ok(Json(reply));
        }
        let puzzle = tokio::time::timeout_at(
            deadline.into(),
            tactic_capture::download_lichess(&command.input),
        )
        .await
        .map_err(|_| {
            ApiError(
                tactic_capture::Rejected::Lookup("Lichess lookup timed out. Try again.".into())
                    .into(),
            )
        })?
        .map_err(ApiError)?;
        accept(&self.writer, move |db| {
            let _permit = permit;
            key.apply(db, &puzzle)
        })
        .await
    }
}

operation_state!(PackIndex { database: PathBuf });

impl PackIndex {
    pub(super) async fn pack_index(&self) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::LichessPacks,
            |c| lichess_catalog::index(c),
        )
        .await
    }
}

operation_state!(PackTheme { database: PathBuf });

impl PackTheme {
    pub(super) async fn pack_theme(&self, theme: String, page: PackCursor) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::LichessPacks,
            move |c| lichess_catalog::theme(c, &theme, page.after),
        )
        .await
    }
}

operation_state!(PackMembers { database: PathBuf });

impl PackMembers {
    pub(super) async fn pack_members(&self, theme: String, band: i64) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::LichessMembers,
            move |c| lichess_catalog::members(c, &theme, band),
        )
        .await
    }
}

operation_state!(PackPending { database: PathBuf });

impl PackPending {
    pub(super) async fn pack_pending(&self, page: PackCursor) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::LichessPlays,
            move |c| full_line_store::pending(c, page.after),
        )
        .await
    }
}

operation_state!(PackResume { database: PathBuf });

impl PackResume {
    pub(super) async fn pack_resume(&self, play: i64) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::LichessPlays,
            move |c| full_line_store::resume_tactics(c, play),
        )
        .await
    }
}

operation_state!(PackStart {
    writer: writer::Writer
});

impl PackStart {
    pub(super) async fn pack_start(&self, input: lichess_play::Start) -> ApiResult {
        accept(&self.writer, move |c| lichess_play::start(c, input)).await
    }
}

operation_state!(PackMove {
    writer: writer::Writer
});

impl PackMove {
    pub(super) async fn pack_move(&self, input: full_line::Move) -> ApiResult {
        accept(&self.writer, move |c| {
            review::move_full_line(
                c,
                input,
                review::FullLineSurface::Tactics {
                    first_card: lichess_play::first_card,
                },
            )
        })
        .await
    }
}

operation_state!(PrepareBookMisses {
    writer: writer::Writer
});

impl PrepareBookMisses {
    pub(super) async fn prepare_book_misses(&self, input: book_miss::RunCommand) -> ApiResult {
        accept(&self.writer, move |db| book_miss::prepare(db, input)).await
    }
}

operation_state!(ApplyBookMisses {
    writer: writer::Writer
});

impl ApplyBookMisses {
    pub(super) async fn apply_book_misses(&self, input: book_miss::RunCommand) -> ApiResult {
        accept(&self.writer, move |db| book_miss::apply(db, input)).await
    }
}

operation_state!(BookMissStatus { database: PathBuf });

impl BookMissStatus {
    pub(super) async fn book_miss_status(&self, input: book_miss::StatusQuery) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::BookMissStatus,
            move |db| book_miss::status(db, input),
        )
        .await
    }
}

operation_state!(BookMissSettings { database: PathBuf });

impl BookMissSettings {
    pub(super) async fn book_miss_settings(&self) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::BookMissSettings,
            |db| book_miss::settings(db),
        )
        .await
    }
}

operation_state!(SaveBookMissSettings {
    writer: writer::Writer
});

impl SaveBookMissSettings {
    pub(super) async fn save_book_miss_settings(
        &self,
        input: book_miss::SettingsCommand,
    ) -> ApiResult {
        accept(&self.writer, move |db| book_miss::save_settings(db, input)).await
    }
}

operation_state!(Archives { database: PathBuf });

impl Archives {
    pub(super) async fn archives(&self, q: Page) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::GamesArchive,
            move |c| games::archive(c, &q.after, 50),
        )
        .await
    }
}

operation_state!(ReadGame { database: PathBuf });

impl ReadGame {
    pub(super) async fn read_game(&self, id: String) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::GameReplay,
            move |c| games::replay(c, &id),
        )
        .await
    }
}

operation_state!(FeedbackRepertoires { database: PathBuf });

impl FeedbackRepertoires {
    pub(super) async fn feedback_repertoires(
        &self,
        game: String,
        query: game_feedback::ChoicesQuery,
    ) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::FeedbackRepertoires,
            move |c| game_feedback::choices(c, game, query),
        )
        .await
    }
}

operation_state!(FeedbackView { database: PathBuf });

impl FeedbackView {
    pub(super) async fn feedback_view(
        &self,
        game: String,
        repertoire: String,
        query: game_feedback::ReadQuery,
    ) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::GameFeedback,
            move |c| game_feedback::read(c, game_feedback::Pair { game, repertoire }, query),
        )
        .await
    }
}

operation_state!(RequestFeedback {
    writer: writer::Writer
});

impl RequestFeedback {
    pub(super) async fn request_feedback(
        &self,
        game: String,
        repertoire: String,
        input: game_feedback::Request,
    ) -> ApiResult {
        accept(&self.writer, move |c| {
            game_feedback::request(c, game_feedback::Pair { game, repertoire }, input)
        })
        .await
    }
}

operation_state!(JobViews { database: PathBuf });

impl JobViews {
    pub(super) async fn job_views(&self) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::GamesStatus,
            |c| job_store::views(c),
        )
        .await
    }
}

operation_state!(StartJob {
    writer: writer::Writer
});

impl StartJob {
    pub(super) async fn start_job(&self, input: jobs::StartJob) -> ApiResult {
        accept(&self.writer, move |c| {
            Ok(json!({"id":job_store::start(c, jobs::NewJob::Command(input))?}))
        })
        .await
    }
}

operation_state!(UploadGames { writer: writer::Writer, staging: uploads::Staging, games_upload_staging: Arc<Semaphore> });

impl UploadGames {
    pub(super) async fn upload_games(&self, input: GamesUpload) -> ApiResult {
        let username = jobs::valid_user(&input.username)
            .map_err(ApiError)?
            .to_owned();
        let staging = self.staging.clone();
        let staged = prepare(
            &self.games_upload_staging,
            || ApiError(uploads::Unavailable.into()),
            move || staging.manual(&input.pgn),
        )
        .await?;
        accept(&self.writer, move |c| {
            let file = staged.id().to_owned();
            let id = job_store::start(c, jobs::NewJob::Upload { username, file })?;
            Ok(json!({"id":id}))
        })
        .await
    }
}

operation_state!(RetryJob {
    writer: writer::Writer
});

impl RetryJob {
    pub(super) async fn retry_job(&self, id: i64) -> ApiResult {
        accept(&self.writer, move |c| {
            job_store::retry(c, id)?;
            Ok(json!({"id":id}))
        })
        .await
    }
}

operation_state!(Settings { database: PathBuf });

impl Settings {
    pub(super) async fn settings(&self) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::ProviderSettings,
            move |c| job_store::settings(c),
        )
        .await
    }
}

operation_state!(SaveSettings {
    writer: writer::Writer
});

impl SaveSettings {
    pub(super) async fn save_settings(
        &self,
        names: std::collections::BTreeMap<String, String>,
    ) -> ApiResult {
        accept(&self.writer, move |c| {
            job_store::save_settings(c, names)?;
            job_store::settings(c)
        })
        .await
    }
}

operation_state!(GameSyncSettings { database: PathBuf });

impl GameSyncSettings {
    pub(super) async fn game_sync_settings(&self) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::GameSyncSettings,
            |c| job_store::game_sync_settings(c),
        )
        .await
    }
}

operation_state!(SaveGameSyncSettings {
    writer: writer::Writer
});

impl SaveGameSyncSettings {
    pub(super) async fn save_game_sync_settings(
        &self,
        settings: job_store::GameSyncSettings,
    ) -> ApiResult {
        accept(&self.writer, move |c| {
            job_store::save_game_sync_settings(c, settings)
        })
        .await
    }
}

operation_state!(OpeningPlaybackSettings { database: PathBuf });

impl OpeningPlaybackSettings {
    pub(super) async fn read(&self) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::OpeningPlaybackSettings,
            |db| opening_playback::read(db),
        )
        .await
    }
}

operation_state!(SaveOpeningPlaybackSettings {
    writer: writer::Writer
});

impl SaveOpeningPlaybackSettings {
    pub(super) async fn save(&self, settings: opening_playback::Settings) -> ApiResult {
        accept(&self.writer, move |db| opening_playback::save(db, settings)).await
    }
}

macro_rules! study_capability {
    ($route:ident, $storage:ty, $factory:ident, $resource:ident) => {
        pub(super) struct $route($storage);

        impl FromRef<App> for $route {
            fn from_ref(app: &App) -> Self {
                Self(study_storage::$factory(app.$resource.clone()))
            }
        }
    };
}

study_capability!(Current, study_storage::Query<(), Option<study::Review>>, current, database);

impl Current {
    pub(super) async fn current(&self) -> ViewResult {
        self.0.execute(()).await.map(json_view).map_err(ApiError)
    }
}

study_capability!(StudyCounts, study_storage::Query<(), Option<serde_json::Value>>, counts, database);

impl StudyCounts {
    pub(super) async fn study_counts(&self) -> axum::response::Response {
        let response = self
            .0
            .execute(())
            .await
            .map(json_view)
            .map_err(ApiError)
            .into_response();
        ([(axum::http::header::CACHE_CONTROL, "no-store")], response).into_response()
    }
}

study_capability!(AddStudyNew, study_storage::Command<daily_store::add_new::Command, daily_store::add_new::Reply>, add_new, writer);

impl AddStudyNew {
    pub(super) async fn add_study_new(&self, command: daily_store::add_new::Command) -> ApiResult {
        command_json(self.0.execute(command).await.map_err(ApiError)?)
    }
}

study_capability!(StudyAddNewStatus, study_storage::Query<String, daily_store::add_new::Reply>, addition_status, database);

impl StudyAddNewStatus {
    pub(super) async fn study_add_new_status(&self, request: String) -> axum::response::Response {
        let response = self
            .0
            .execute(request)
            .await
            .map(json_view)
            .map_err(ApiError)
            .into_response();
        ([(axum::http::header::CACHE_CONTROL, "no-store")], response).into_response()
    }
}

study_capability!(NextReview, study_storage::Command<study::Next, Option<study::Review>>, next, writer);

impl NextReview {
    pub(super) async fn next_review(&self, input: study::Next) -> ApiResult {
        command_json(self.0.execute(input).await.map_err(ApiError)?)
    }
}

study_capability!(Answer, study_storage::Command<study::AnswerIntentV1, study::AcceptedView>, answer, writer);

impl Answer {
    pub(super) async fn answer(&self, input: study::AnswerWire) -> ApiResult {
        command_json(self.0.execute(input.into()).await.map_err(ApiError)?)
    }
}

study_capability!(
    OpeningLineCommand,
    study_storage::Command<crate::opening_line::Command, serde_json::Value>,
    opening_line,
    writer
);

impl OpeningLineCommand {
    pub(super) async fn opening_line(&self, input: crate::opening_line::Command) -> ApiResult {
        command_json(self.0.execute(input).await.map_err(ApiError)?)
    }
}

study_capability!(StudyPuzzleMove, study_storage::Command<full_line::Move, full_line::MoveReply>, puzzle_move, writer);

impl StudyPuzzleMove {
    pub(super) async fn study_puzzle_move(&self, input: full_line::Move) -> ApiResult {
        command_json(self.0.execute(input).await.map_err(ApiError)?)
    }
}

operation_state!(Context { database: PathBuf });

impl Context {
    pub(super) async fn context(&self, id: i64) -> ViewResult {
        use optional_read::{Reader, encode, project_before};
        const GAMES_SQL_STEPS: u32 = 50_000;
        let deadline = Instant::now() + optional_read::DEADLINE;
        let database = &self.database;
        let (source, base) = project_before(
            Reader::StudyContext,
            database.clone(),
            deadline,
            optional_read::VM_BUDGET - GAMES_SQL_STEPS,
            move |db, _| study_store::context_source(db, id),
            |source, deadline, cancelled| {
                let base = encode(&source.context, deadline, cancelled)?;
                Ok((source, base))
            },
        )
        .await
        .map_err(ApiError)?;
        let body = if let (Some(repertoire), Some(version)) =
            (source.repertoire_id, source.answer_version)
        {
            // Base context is already available. Only the remaining request time
            // and at most 50 ms are available for the independent Games read.
            let enrichment_deadline = deadline.min(Instant::now() + Duration::from_millis(50));
            project_before(
                Reader::StudyGameContext,
                database.clone(),
                enrichment_deadline,
                GAMES_SQL_STEPS,
                move |db, _| {
                    let mut context = source.context;
                    if let Some((game, ply, played)) =
                        games::mismatch_context(db, &source.position_id, &repertoire, &version)?
                    {
                        context.game_id = Some(game);
                        context.ply = Some(ply);
                        context.played = Some(played);
                    }
                    Ok(context)
                },
                encode,
            )
            .await
            .unwrap_or(base)
        } else {
            base
        };
        Ok(json_view(body))
    }
}

operation_state!(OpponentMove { database: PathBuf });

impl OpponentMove {
    pub(super) async fn opponent_move(&self, id: i64) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::StudyOpponentMove,
            move |c| {
                let Some(anchor) = study_store::game_anchor(c, id)? else {
                    return Ok(None);
                };
                games::preceding_move(c, &anchor.game_id, anchor.ply, &anchor.fen)
            },
        )
        .await
    }
}

owned_operation!(CoverageReport { database: PathBuf }, crate::coverage::read, (id: String, page: crate::coverage::Page) -> ViewResult);
owned_operation!(CoverageGaps { database: PathBuf }, crate::coverage::gaps, (id: String, page: crate::coverage::Page) -> ViewResult);
owned_operation!(CoverageStudied { database: PathBuf }, crate::coverage::studied, (id: String) -> ViewResult);
owned_operation!(ApplyCoverage { database: PathBuf, writer: writer::Writer }, crate::coverage::apply, (id: String, input: crate::coverage::Apply) -> ApiResult);
pub(super) struct StartCoverage {
    database: PathBuf,
    writer: writer::Writer,
    shutdown: tokio::sync::watch::Receiver<bool>,
}

impl FromRef<App> for StartCoverage {
    fn from_ref(app: &App) -> Self {
        Self {
            database: app.database.clone(),
            writer: app.writer.clone(),
            shutdown: app.shutdown.subscribe(),
        }
    }
}

impl StartCoverage {
    pub(super) async fn call(self, scan: crate::coverage::Scan) -> ApiResult {
        crate::coverage::start(self.database, self.writer, self.shutdown, scan).await
    }
}

owned_operation!(ReviewGap { database: PathBuf, opening_engine: Option<opening_engine::Endpoint> }, crate::coverage::review::review, (address: crate::coverage::review::Address) -> Result<Json<crate::coverage::review::Reply>, ApiError>);
owned_operation!(PreviewGapEdit { database: PathBuf, content_preparation: Arc<Semaphore> }, crate::gap_edit::preview, (input: crate::gap_edit::Preview) -> ApiResult);
owned_operation!(ReplaceGap { database: PathBuf, writer: writer::Writer, content_preparation: Arc<Semaphore> }, crate::gap_edit::replace, (input: crate::gap_edit::Replace) -> ApiResult);
owned_operation!(CorrectGap { database: PathBuf, content_preparation: Arc<Semaphore> }, crate::gap_edit::correct, (input: crate::gap_edit::Correct) -> ApiResult);
owned_operation!(SaveGap { database: PathBuf, writer: writer::Writer, content_preparation: Arc<Semaphore> }, crate::gap_edit::save, (input: crate::gap_edit::Save) -> ApiResult);
owned_operation!(GapSaveProgress { database: PathBuf }, crate::gap_edit::progress, (command: String) -> crate::ViewResult);
owned_operation!(StudyMoveReview { database: PathBuf }, crate::study_move_review::read, (address: crate::study_move_review::Address) -> ApiResult);
owned_operation!(StudyMoveEvidence { database: PathBuf, opening_engine: Option<opening_engine::Endpoint> }, crate::study_move_review::evidence, (input: crate::study_move_review::Evidence) -> ApiResult);
owned_operation!(PreviewStudyMoveEdit { database: PathBuf, content_preparation: Arc<Semaphore> }, crate::study_move_review::preview, (edit: crate::study_move_review::Edit) -> ApiResult);
owned_operation!(ApplyStudyMoveEdit { database: PathBuf, writer: writer::Writer, content_preparation: Arc<Semaphore> }, crate::study_move_review::apply, (input: crate::study_move_review::Confirm) -> ApiResult);
owned_operation!(BrowseEngineMoves { opening_engine: Option<opening_engine::Endpoint> }, crate::opening_engine::browse, (request: crate::opening_engine::BrowseRequest) -> ViewResult);
owned_operation!(BrowseSimilarMoves { database: PathBuf }, crate::repertoire_similarity::browse, (request: crate::repertoire_similarity::BrowseRequest) -> crate::ViewResult);

owned_operation!(ApprovedEditPage { database: PathBuf, content_preparation: Arc<Semaphore> }, crate::study_move_review::approved::page, (request: crate::study_move_review::approved::Page) -> ApiResult);
owned_operation!(SubmitApprovedEdit { database: PathBuf, writer: writer::Writer, content_preparation: Arc<Semaphore>, approved_edits_available: bool }, crate::study_move_review::approved::submit, (request: crate::study_move_review::approved::Approval) -> ApiResult);
owned_operation!(ApprovedEditStatus { database: PathBuf }, crate::study_move_review::approved::status, (request: crate::study_move_review::approved::Status) -> ApiResult);
