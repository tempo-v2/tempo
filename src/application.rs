//! Named application operations for the HTTP routes. Connection and writer
//! handles stay in application composition and the persistence owners.
use super::{
    ApiError, ApiResult, GamesUpload, PackCursor, Page, RepertoirePage, SaveOpening, ViewResult,
    apply_opening, apply_puzzle, prepare,
};
use crate::{
    book_miss, catalog, daily_store, db, full_line, full_line_store, game_feedback, games,
    job_store, jobs, lichess_catalog, lichess_play, opening_engine, opening_miss, optional_read,
    queue, queue_store, review, study, study_store, tactic_capture, tactic_import,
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
            games_upload_staging: Arc::new(Semaphore::new(2)),
            games_pgn_receive: Arc::new(Semaphore::new(1)),
            tactics_pgn_receive: Arc::new(Semaphore::new(1)),
        }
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

#[derive(Clone)]
pub(super) struct Openings {
    database: PathBuf,
    writer: writer::Writer,
    content_preparation: Arc<Semaphore>,
}

impl FromRef<App> for Openings {
    fn from_ref(app: &App) -> Self {
        Self {
            database: app.database.clone(),
            writer: app.writer.clone(),
            content_preparation: app.content_preparation.clone(),
        }
    }
}

impl Openings {
    pub(super) async fn openings(&self, q: Page) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::Openings,
            move |c| catalog::openings(c, &q.after),
        )
        .await
    }

    pub(super) async fn repertoires(&self, page: RepertoirePage) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::Repertoires,
            move |c| catalog::repertoires(c, &page.after, &page.color),
        )
        .await
    }

    pub(super) async fn repertoire(&self, id: String, color: String) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::RepertoireChoice,
            move |c| catalog::repertoire(c, &id, &color),
        )
        .await
    }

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

    pub(super) async fn preview_opening_miss(&self, input: opening_miss::Preview) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::OpeningMissPreview,
            |db| opening_miss::preview(db, input),
        )
        .await
    }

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

    pub(super) async fn new_opening_settings(&self) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::OpeningSettings,
            |c| queue_store::new_opening_settings(c),
        )
        .await
    }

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

#[derive(Clone)]
pub(super) struct Tactics {
    database: PathBuf,
    writer: writer::Writer,
    content_preparation: Arc<Semaphore>,
}

impl FromRef<App> for Tactics {
    fn from_ref(app: &App) -> Self {
        Self {
            database: app.database.clone(),
            writer: app.writer.clone(),
            content_preparation: app.content_preparation.clone(),
        }
    }
}

impl Tactics {
    pub(super) async fn tactics(&self, q: Page) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::Tactics,
            move |c| catalog::tactics(c, &q.after),
        )
        .await
    }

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

    pub(super) async fn capture_context(&self) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::CaptureContext,
            |db| Ok(json!({"dataset":db::dataset(db)?})),
        )
        .await
    }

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

    pub(super) async fn pack_index(&self) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::LichessPacks,
            |c| lichess_catalog::index(c),
        )
        .await
    }

    pub(super) async fn pack_theme(&self, theme: String, page: PackCursor) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::LichessPacks,
            move |c| lichess_catalog::theme(c, &theme, page.after),
        )
        .await
    }

    pub(super) async fn pack_members(&self, theme: String, band: i64) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::LichessMembers,
            move |c| lichess_catalog::members(c, &theme, band),
        )
        .await
    }

    pub(super) async fn pack_pending(&self, page: PackCursor) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::LichessPlays,
            move |c| full_line_store::pending(c, page.after),
        )
        .await
    }

    pub(super) async fn pack_resume(&self, play: i64) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::LichessPlays,
            move |c| full_line_store::resume_tactics(c, play),
        )
        .await
    }

    pub(super) async fn pack_start(&self, input: lichess_play::Start) -> ApiResult {
        accept(&self.writer, move |c| lichess_play::start(c, input)).await
    }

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

#[derive(Clone)]
pub(super) struct Games {
    database: PathBuf,
    writer: writer::Writer,
    staging: uploads::Staging,
    games_upload_staging: Arc<Semaphore>,
}

impl FromRef<App> for Games {
    fn from_ref(app: &App) -> Self {
        Self {
            database: app.database.clone(),
            writer: app.writer.clone(),
            staging: app.staging.clone(),
            games_upload_staging: app.games_upload_staging.clone(),
        }
    }
}

impl Games {
    pub(super) async fn prepare_book_misses(&self, input: book_miss::RunCommand) -> ApiResult {
        accept(&self.writer, move |db| book_miss::prepare(db, input)).await
    }

    pub(super) async fn apply_book_misses(&self, input: book_miss::RunCommand) -> ApiResult {
        accept(&self.writer, move |db| book_miss::apply(db, input)).await
    }

    pub(super) async fn book_miss_status(&self, input: book_miss::StatusQuery) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::BookMissStatus,
            move |db| book_miss::status(db, input),
        )
        .await
    }

    pub(super) async fn book_miss_settings(&self) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::BookMissSettings,
            |db| book_miss::settings(db),
        )
        .await
    }

    pub(super) async fn save_book_miss_settings(
        &self,
        input: book_miss::SettingsCommand,
    ) -> ApiResult {
        accept(&self.writer, move |db| book_miss::save_settings(db, input)).await
    }

    pub(super) async fn archives(&self, q: Page) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::GamesArchive,
            move |c| games::archive(c, &q.after, 50),
        )
        .await
    }

    pub(super) async fn read_game(&self, id: String) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::GameReplay,
            move |c| games::replay(c, &id),
        )
        .await
    }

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

    pub(super) async fn job_views(&self) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::GamesStatus,
            |c| job_store::views(c),
        )
        .await
    }

    pub(super) async fn start_job(&self, input: jobs::StartJob) -> ApiResult {
        accept(&self.writer, move |c| {
            Ok(json!({"id":job_store::start(c, jobs::NewJob::Command(input))?}))
        })
        .await
    }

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

    pub(super) async fn retry_job(&self, id: i64) -> ApiResult {
        accept(&self.writer, move |c| {
            job_store::retry(c, id)?;
            Ok(json!({"id":id}))
        })
        .await
    }

    pub(super) async fn settings(&self) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::ProviderSettings,
            move |c| job_store::settings(c),
        )
        .await
    }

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

    pub(super) async fn game_sync_settings(&self) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::GameSyncSettings,
            |c| job_store::game_sync_settings(c),
        )
        .await
    }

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

#[derive(Clone)]
pub(super) struct Study {
    database: PathBuf,
    writer: writer::Writer,
}

impl FromRef<App> for Study {
    fn from_ref(app: &App) -> Self {
        Self {
            database: app.database.clone(),
            writer: app.writer.clone(),
        }
    }
}

impl Study {
    pub(super) async fn current(&self) -> ViewResult {
        read_view(
            self.database.clone(),
            optional_read::Reader::CurrentStudy,
            move |c| study_store::current(c),
        )
        .await
    }

    pub(super) async fn study_counts(&self) -> axum::response::Response {
        let response = read_view(
            self.database.clone(),
            optional_read::Reader::Counts,
            review::counts,
        )
        .await
        .into_response();
        ([(axum::http::header::CACHE_CONTROL, "no-store")], response).into_response()
    }

    pub(super) async fn add_study_new(&self, command: daily_store::add_new::Command) -> ApiResult {
        accept(&self.writer, move |db| {
            daily_store::add_new::submit(db, command, chrono::Utc::now().timestamp())
        })
        .await
    }

    pub(super) async fn study_add_new_status(&self, request: String) -> axum::response::Response {
        let response = read_view(
            self.database.clone(),
            optional_read::Reader::StudyAddition,
            move |db| daily_store::add_new::status(db, &request),
        )
        .await
        .into_response();
        ([(axum::http::header::CACHE_CONTROL, "no-store")], response).into_response()
    }

    pub(super) async fn next_review(&self, input: study::Next) -> ApiResult {
        accept(&self.writer, move |c| review::next(c, input)).await
    }

    pub(super) async fn answer(&self, input: study::AnswerWire) -> ApiResult {
        accept(&self.writer, move |c| review::answer(c, input.into())).await
    }

    pub(super) async fn study_puzzle_move(&self, input: full_line::Move) -> ApiResult {
        accept(&self.writer, move |c| {
            review::move_full_line(c, input, review::FullLineSurface::Study)
        })
        .await
    }

    pub(super) async fn context(&self, id: i64) -> ViewResult {
        use optional_read::{Reader, encode, project_before};
        let deadline = Instant::now() + optional_read::DEADLINE;
        let database = &self.database;
        let (source, base) = project_before(
            Reader::StudyContext,
            database.clone(),
            deadline,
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

impl FromRef<App> for crate::coverage::ReportOperations {
    fn from_ref(app: &App) -> Self {
        Self::new(app.database.clone(), app.writer.clone())
    }
}

impl FromRef<App> for crate::gap_edit::EditOperations {
    fn from_ref(app: &App) -> Self {
        Self::new(
            app.database.clone(),
            app.writer.clone(),
            app.content_preparation.clone(),
        )
    }
}

impl FromRef<App> for crate::study_move_review::ReviewOperations {
    fn from_ref(app: &App) -> Self {
        Self::new(
            app.database.clone(),
            app.writer.clone(),
            app.content_preparation.clone(),
            app.opening_engine.clone(),
        )
    }
}

impl FromRef<App> for crate::coverage::ScanOperations {
    fn from_ref(app: &App) -> Self {
        Self::new(
            app.database.clone(),
            app.writer.clone(),
            app.shutdown.clone(),
        )
    }
}

impl FromRef<App> for crate::coverage::review::GapReviewOperations {
    fn from_ref(app: &App) -> Self {
        Self::new(app.database.clone(), app.opening_engine.clone())
    }
}

impl FromRef<App> for crate::opening_engine::EngineBrowse {
    fn from_ref(app: &App) -> Self {
        Self::new(app.opening_engine.clone())
    }
}

impl FromRef<App> for crate::repertoire_similarity::SimilarityBrowse {
    fn from_ref(app: &App) -> Self {
        Self::new(app.database.clone())
    }
}
