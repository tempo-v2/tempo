//! Named application operations for the HTTP routes. Connection and writer
//! handles stay in application composition and the persistence owners.
pub(crate) mod requests;
use requests::{GamesUpload, PackCursor, Page, SaveOpening};
use crate::http_result::{ApiError, ApiResult, ViewResult};
use crate::command_delivery::{prepare_before, prepare_controlled_before};
use crate::{
    book_miss, catalog, daily_store, db, full_line, full_line_store, game_feedback, games,
    job_store, jobs, lichess_catalog, lichess_play, opening_engine, opening_miss, coverage_defaults, opening_playback,
    opening_reply_job, queue, study, tactic_capture, tactic_import, tactic_worker_socket, uploads,
    writer,
};
use anyhow::Result;
use axum::{
    Json,
    extract::FromRef,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use db::interactive::{Command, Query, commands, opening_reads, queries, study as study_storage};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::{path::PathBuf, sync::Arc, time::{Duration, Instant}};
use tokio::sync::Semaphore;

const GAMES_UPLOAD_SLOT_COUNT: u32 = 2;
const CONTENT_PREPARATION_SLOT_COUNT: u32 = 2;

static LICHESS_CAPTURE: Semaphore = Semaphore::const_new(1);

pub(super) type App = Arc<Runtime>;
pub(super) struct Runtime {
    database: PathBuf,
    explorer: Option<crate::explorer_provider::Endpoint>,
    pub(super) drill: crate::drill::Service,
    opening_engine: Option<opening_engine::Endpoint>,
    tactic_verification: Option<opening_engine::VerificationEndpoint>,
    shutdown: tokio::sync::watch::Sender<bool>,
    study_preparation: Option<tokio::sync::watch::Receiver<()>>,
    writer: writer::Writer,
    staging: Option<uploads::Staging>,
    game_jobs: jobs::Admission,
    opening_reply_worker: Option<opening_reply_job::Wake>,
    opening_patterns: Option<crate::opening_patterns::Wake>,
    content_preparation: Arc<Semaphore>,
    games_upload_staging: Arc<Semaphore>,
    games_upload_receipts: Arc<Semaphore>,
    #[cfg(test)]
    upload_decode_checkpoint: Option<Arc<dyn Fn() + Send + Sync>>,
    games_pgn_receive: Arc<Semaphore>,
    tactics_pgn_receive: Arc<Semaphore>,
    note_receive: Arc<Semaphore>,
}

impl Runtime {
    pub(super) fn new(
        database: PathBuf,
        writer: writer::Writer,
        staging: Option<uploads::Staging>,
    ) -> Self {
        Self {
            drill: crate::drill::Service::with_misses(database.clone(), crate::drill::Writer::new(writer.clone())),
            explorer: None,
            database,
            opening_engine: None,
            tactic_verification: None,
            shutdown: tokio::sync::watch::channel(false).0,
            study_preparation: None,
            writer,
            game_jobs: if staging.is_some() {
                jobs::Admission::Enabled
            } else {
                jobs::Admission::Unavailable
            },
            opening_reply_worker: None,
            opening_patterns: None,
            staging,
            content_preparation: Arc::new(Semaphore::new(CONTENT_PREPARATION_SLOT_COUNT as usize)),
            games_upload_staging: Arc::new(Semaphore::new(GAMES_UPLOAD_SLOT_COUNT as usize)),
            games_upload_receipts: Arc::new(Semaphore::new(1)),
            #[cfg(test)]
            upload_decode_checkpoint: None,
            games_pgn_receive: Arc::new(Semaphore::new(1)),
            tactics_pgn_receive: Arc::new(Semaphore::new(1)),
            note_receive: Arc::new(Semaphore::new(1)),
        }
    }

    pub(super) fn with_explorer(
        mut self,
        explorer: Option<crate::explorer_provider::Endpoint>,
    ) -> Self {
        self.explorer = explorer;
        self
    }

    pub(super) fn with_opening_reply_worker(
        mut self,
        worker: Option<opening_reply_job::Wake>,
    ) -> Self {
        self.opening_reply_worker = worker;
        self
    }

    pub(super) fn with_opening_patterns(
        mut self,
        worker: Option<crate::opening_patterns::Wake>,
    ) -> Self {
        self.opening_patterns = worker;
        self
    }

    pub(super) fn with_games_worker(mut self, ready: tokio::sync::watch::Receiver<bool>) -> Self {
        self.game_jobs = jobs::Admission::Worker(ready);
        self
    }

    pub(super) fn with_workers(
        mut self,
        shutdown: tokio::sync::watch::Sender<bool>,
    ) -> (Self, Option<tactic_worker_socket::Handoff>) {
        self.shutdown = shutdown;
        let handoff = match tactic_worker_socket::start(
            &self.database,
            self.writer.clone(),
            self.shutdown.subscribe(),
        ) {
            Ok(handoff) => {
                self.opening_engine =
                    Some(opening_engine::Endpoint::new(&self.database, handoff.owner));
                self.tactic_verification = Some(opening_engine::VerificationEndpoint::new(
                    &self.database,
                    handoff.owner,
                ));
                Some(handoff)
            }
            Err(error) => {
                eprintln!("Tactic worker handoff unavailable: {error:#}");
                None
            }
        };
        (self, handoff)
    }

    pub(super) fn with_study_preparation(
        mut self,
        preparation: tokio::sync::watch::Receiver<()>,
    ) -> Self {
        self.study_preparation = Some(preparation);
        self
    }

    pub(super) fn study_preparation(&self) -> Option<tokio::sync::watch::Receiver<()>> {
        self.study_preparation.clone()
    }

    pub(super) fn games_pgn_receive(&self) -> Arc<Semaphore> {
        self.games_pgn_receive.clone()
    }

    pub(super) fn tactics_pgn_receive(&self) -> Arc<Semaphore> {
        self.tactics_pgn_receive.clone()
    }

    pub(super) fn drain_game_uploads(&self) -> impl Future<Output = ()> + use<> {
        let slots = self.games_upload_staging.clone();
        let receipts = self.games_upload_receipts.clone();
        async move {
            // A timed-out delivery can leave a physical decoder or stage active.
            let _receipt = receipts.acquire().await;
            let _staging = slots.acquire_many(GAMES_UPLOAD_SLOT_COUNT).await;
        }
    }

    pub(super) async fn drain_content_preparation(&self) {
        let _content = self.content_preparation.acquire_many(CONTENT_PREPARATION_SLOT_COUNT).await;
        let _tactic = TACTIC_PARSE.acquire().await;
    }

    #[cfg(test)]
    pub(super) fn with_test_shutdown(mut self, shutdown: tokio::sync::watch::Sender<bool>) -> Self {
        self.shutdown = shutdown;
        self
    }

    #[cfg(test)]
    pub(super) fn with_test_engine(mut self, owner: u32) -> Self {
        self.opening_engine = Some(opening_engine::Endpoint::new(&self.database, owner));
        self.tactic_verification = Some(opening_engine::VerificationEndpoint::new(&self.database, owner));
        self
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
    pub(super) fn with_upload_decode_checkpoint(
        mut self,
        checkpoint: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        self.upload_decode_checkpoint = Some(Arc::new(checkpoint));
        self
    }

    #[cfg(test)]
    pub(super) fn test_upload_slots(&self) -> Arc<Semaphore> {
        self.games_upload_staging.clone()
    }
}

fn command_json(value: impl Serialize) -> ApiResult {
    Ok(Json(
        serde_json::to_value(value).map_err(|error| ApiError(error.into()))?,
    ))
}

use crate::json_view::json_view;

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

macro_rules! store_capability {
    ($route:ident, $storage:ty, $factory:path, $resource:ident) => {
        pub(super) struct $route($storage);

        impl FromRef<App> for $route {
            fn from_ref(app: &App) -> Self {
                Self($factory(app.$resource.clone()))
            }
        }
    };
}

owned_operation!(SparReviewStart { database: PathBuf, writer: writer::Writer, opening_engine: Option<opening_engine::Endpoint> }, crate::spar::review::start, (received: tokio::time::Instant, admission: crate::optional_read::Admission, input: crate::spar::review::Start) -> ApiResult);
pub(super) async fn paste_preview(path: PathBuf, input: crate::paste_book::Input, received_at: Instant) -> ViewResult {
    crate::paste_book::read(path, input, received_at, crate::study_disclosure::withheld_opening_positions).await
}

pub(super) async fn review_command(path: PathBuf, writer: writer::Writer, action: String, input: crate::paste_review::Input, start: Instant) -> ViewResult {
    crate::paste_review::command(path, writer, action, input, start, crate::study_disclosure::withheld_opening_positions).await
}

pub(super) async fn review_status(path: PathBuf, input: crate::paste_review::Address) -> ViewResult {
    crate::paste_review::status(path, input, crate::study_disclosure::withheld_opening_positions).await
}

owned_operation!(PastePreview { database: PathBuf }, paste_preview, (input: crate::paste_book::Input, received_at: std::time::Instant) -> ViewResult);
owned_operation!(ReviewCommand { database: PathBuf, writer: writer::Writer }, review_command, (action: String, input: crate::paste_review::Input, start: Instant) -> ViewResult);
owned_operation!(ReviewStatus { database: PathBuf }, review_status, (input: crate::paste_review::Address) -> ViewResult);
owned_operation!(SparReviewStatus { database: PathBuf }, spar_review_status, (input: crate::spar::review::Address) -> ViewResult);
owned_operation!(SparEvidence { database: PathBuf, writer: writer::Writer }, crate::spar::prepare_evidence, (admission: crate::optional_read::Admission, input: crate::spar::EvidenceRequest) -> ApiResult);
owned_operation!(SparReport { database: PathBuf, writer: writer::Writer }, spar_report, (admission: crate::optional_read::Admission, input: crate::spar::ReportRequest) -> ViewResult);

async fn spar_review_status(database: PathBuf, input: crate::spar::review::Address) -> ViewResult {
    crate::spar::review::status(database, input, opening_reads::authorize_spar_report).await
}

async fn spar_report(
    database: PathBuf,
    writer: writer::Writer,
    admission: crate::optional_read::Admission,
    input: crate::spar::ReportRequest,
) -> ViewResult {
    crate::spar::prepare_report(database, writer, admission, input, opening_reads::authorize_spar_report)
        .await
        .map(crate::json_view::json_view)
}
async fn spar_read(database: PathBuf, query: crate::spar::Browse) -> ViewResult {
    crate::spar::read(database, query, opening_reads::spar_protected_positions).await
}

owned_operation!(SparRead { database: PathBuf }, spar_read, (query: crate::spar::Browse) -> ViewResult);
pub(super) struct SparCommand {
    pub(super) commands: crate::spar::CommandStore,
    pub(super) review: crate::spar::review::Offer,
}

impl FromRef<App> for SparCommand {
    fn from_ref(app: &App) -> Self {
        Self {
            commands: crate::spar::CommandStore::new(
                app.database.clone(),
                app.writer.clone(),
                opening_reads::authorize_spar_prefix,
            ),
            review: crate::spar::review::Offer::new(
                app.database.clone(),
                app.writer.clone(),
                app.opening_engine.clone(),
            ),
        }
    }
}

impl SparCommand {
    pub(super) async fn call(self, command: crate::spar::Command) -> ApiResult {
        let (receipt, offer) = self.commands.execute(command).await?;
        if let Some(input) = offer {
            self.review.offer(input);
        }
        Ok(Json(receipt))
    }
}

store_capability!(OpeningForEdit, Query<crate::opening_edit::Locate, crate::opening_edit::Located>, queries::opening_for_edit, database);

impl OpeningForEdit {
    pub(super) async fn locate(&self, input: crate::opening_edit::Locate) -> ViewResult {
        self.0.execute(input).await.map(json_view).map_err(ApiError)
    }
}

pub(super) struct PreviewOpeningBranch(PathBuf);

impl FromRef<App> for PreviewOpeningBranch {
    fn from_ref(app: &App) -> Self {
        Self(app.database.clone())
    }
}

impl PreviewOpeningBranch {
    pub(super) async fn read(
        self, admission: crate::optional_read::Admission, input: crate::opening_reply_edit::BranchQuery,
    ) -> ViewResult {
        opening_reads::branch(self.0, admission, input).await.map(json_view).map_err(ApiError)
    }
}

pub(super) struct PreviewOpeningRemoval(PathBuf);

impl FromRef<App> for PreviewOpeningRemoval {
    fn from_ref(app: &App) -> Self {
        Self(app.database.clone())
    }
}
impl PreviewOpeningRemoval {
    pub(super) async fn read(&self, input: crate::opening_reply_edit::RemoveQuery) -> ViewResult {
        opening_reads::removal(self.0.clone(), input).await.map(json_view).map_err(ApiError)
    }
}

pub(super) struct PreviewOpeningReplacement(PathBuf);

impl FromRef<App> for PreviewOpeningReplacement {
    fn from_ref(app: &App) -> Self {
        Self(app.database.clone())
    }
}

impl PreviewOpeningReplacement {
    pub(super) async fn read(&self, admission: crate::optional_read::Admission, input: crate::opening_reply_edit::ReplaceReply) -> ViewResult {
        opening_reads::replacement(self.0.clone(), admission, input).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(OpeningEditStatus, Query<opening_reply_job::Lookup, opening_reply_job::Status>, queries::opening_edit_status, database);

impl OpeningEditStatus {
    pub(super) async fn read(&self, input: opening_reply_job::Lookup) -> ViewResult {
        self.0.execute(input).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(Repertoires, queries::Repertoires, queries::repertoires, database);

impl Repertoires {
    pub(super) async fn repertoires(
        &self,
        selection: catalog::RepertoireSelection,
        dataset: Option<String>,
    ) -> ViewResult {
        self.0
            .execute(selection, dataset)
            .await
            .map(json_view)
            .map_err(ApiError)
    }
}

store_capability!(
    Repertoire,
    Query<(String, String, Option<String>), Option<catalog::Repertoire>>,
    queries::repertoire,
    database
);

impl Repertoire {
    pub(super) async fn repertoire(
        &self,
        id: String,
        color: String,
        dataset: Option<String>,
    ) -> ViewResult {
        self.0
            .execute((id, color, dataset))
            .await
            .map(json_view)
            .map_err(ApiError)
    }
}

store_capability!(RepertoireLines, queries::RepertoireLines, queries::repertoire_lines, database);

impl RepertoireLines {
    pub(super) async fn lines(
        &self,
        id: String,
        color: String,
        dataset: String,
        after: String,
        disclosure_basis: Option<String>,
    ) -> ViewResult {
        self.0
            .execute((id, color, dataset, after, disclosure_basis))
            .await
            .map(json_view)
            .map_err(ApiError)
    }
}

store_capability!(RenameRepertoire, Command<(String, String, catalog::RenameRepertoire), catalog::RenameResult>, commands::rename_repertoire, writer);

impl RenameRepertoire {
    pub(super) async fn rename(
        &self,
        id: String,
        color: String,
        input: catalog::RenameRepertoire,
    ) -> ApiResult {
        command_json(self.0.execute((id, color, input)).await.map_err(ApiError)?)
    }
}

pub(super) struct EditOpeningOperation {
    save: Command<crate::opening_edit::Prepared, Value>,
    replace: Command<(opening_reply_job::ReplyCommand, bool), opening_reply_job::Submission>,
    worker: Option<opening_reply_job::Wake>,
    source: commands::EditOpeningPreparation,
    content_preparation: Arc<Semaphore>,
    shutdown: tokio::sync::watch::Receiver<bool>,
}

impl FromRef<App> for EditOpeningOperation {
    fn from_ref(app: &App) -> Self {
        Self {
            save: commands::edit_opening(app.writer.clone()),
            replace: commands::replace_opening_reply(app.writer.clone()),
            worker: app.opening_reply_worker.clone(),
            source: commands::EditOpeningPreparation::new(app.database.clone()),
            content_preparation: app.content_preparation.clone(),
            shutdown: app.shutdown.subscribe(),
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
pub(super) enum OpeningEditInput {
    Current(OpeningEdit),
    Predecessor(crate::opening_edit::Edit),
}

#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum OpeningEdit {
    EditRoute(crate::opening_edit::Edit),
    TrimRoute(crate::opening_edit::Edit),
    TrimBranch(crate::opening_reply_edit::TrimBranch),
    ReplaceReply(crate::opening_reply_edit::ReplaceReply),
    RemoveReply(crate::opening_reply_edit::RemoveReply),
}

impl EditOpeningOperation {
    pub(super) async fn edit_opening(self, input: OpeningEditInput) -> Result<Response, ApiError> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let busy = || ApiError(writer::Unavailable.into());
        match input {
            OpeningEditInput::Predecessor(input) => {
                let receipt = prepare_before(&self.content_preparation, busy, deadline, Some(self.shutdown.clone()), move |stopped| {
                    self.source.replay_predecessor(input, stopped)
                })
                .await?;
                Ok(Json(receipt).into_response())
            }
            OpeningEditInput::Current(edit @ (OpeningEdit::EditRoute(_) | OpeningEdit::TrimRoute(_))) => {
                use crate::opening_edit::{RouteEditDelivery, route_edit_receipt};
                let delivery = prepare_before(&self.content_preparation, busy, deadline, Some(self.shutdown.clone()), move |stopped| {
                    match edit {
                        OpeningEdit::EditRoute(input) => self.source.execute(input, stopped),
                        OpeningEdit::TrimRoute(input) => self.source.trim(input, stopped),
                        _ => unreachable!(),
                    }
                })
                .await?;
                let receipt = match delivery {
                    RouteEditDelivery::Replay(receipt) => receipt,
                    RouteEditDelivery::Prepared(prepared) => {
                        let scope = prepared.repertoire_scope();
                        route_edit_receipt(self.save.execute_before(prepared, deadline).await.map_err(ApiError)?, scope)
                    }
                };
                Ok(Json(receipt).into_response())
            }
            OpeningEditInput::Current(OpeningEdit::TrimBranch(input)) => {
                self.publish_reply(opening_reply_job::ReplyCommand::Branch(input)).await
            }
            OpeningEditInput::Current(OpeningEdit::ReplaceReply(input)) => {
                self.publish_reply(opening_reply_job::ReplyCommand::Replace(input))
                    .await
            }
            OpeningEditInput::Current(OpeningEdit::RemoveReply(input)) => {
                self.publish_reply(opening_reply_job::ReplyCommand::Remove(input))
                    .await
            }
        }
    }

    async fn publish_reply(
        self,
        input: opening_reply_job::ReplyCommand,
    ) -> Result<Response, ApiError> {
        let worker = self.worker.filter(opening_reply_job::Wake::ready);
        let reply = self
            .replace
            .execute((input, worker.is_some()))
            .await
            .map_err(ApiError)?;
        Ok(match reply {
            opening_reply_job::Submission::Pending(command) => {
                if let Some(worker) = worker {
                    worker.notify();
                }
                (
                    StatusCode::ACCEPTED,
                    Json(serde_json::json!({"kind":"pending", "command":command})),
                )
                    .into_response()
            }
            opening_reply_job::Submission::Saved(receipt) => Json(receipt).into_response(),
            opening_reply_job::Submission::Failed { code, error } => (
                StatusCode::CONFLICT,
                Json(serde_json::json!({"code":code, "error":error})),
            )
                .into_response(),
        })
    }
}

pub(super) struct SaveOpeningOperation {
    save: Command<commands::OpeningSave, catalog::SavedOpening>,
    content_preparation: Arc<Semaphore>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    receipts: opening_reads::SaveReceipts,
}

impl FromRef<App> for SaveOpeningOperation {
    fn from_ref(app: &App) -> Self {
        Self {
            save: commands::save_opening(app.writer.clone()),
            receipts: opening_reads::SaveReceipts::new(app.database.clone()),
            content_preparation: app.content_preparation.clone(),
            shutdown: app.shutdown.subscribe(),
        }
    }
}

impl SaveOpeningOperation {
    pub(super) async fn save_opening(&self, input: SaveOpening) -> ApiResult {
        let deadline = Instant::now() + Duration::from_secs(10);
        let identity = input.identity().map_err(ApiError)?;
        let receipt_checked = if let Some(identity) = identity.clone() {
            match self.receipts.lookup(identity).await
            {
                Ok(Some(receipt)) => return command_json(receipt),
                Ok(None) => true,
                Err(error) if error.is::<crate::optional_read::Unavailable>() => false,
                Err(error) => return Err(ApiError(error)),
            }
        } else {
            true
        };
        let destination = input.destination.clone();
        let source = input.source_opening.clone();
        let dataset = input.dataset.clone();
        let (plan, variations, positions) = prepare_before(
            &self.content_preparation,
            || ApiError(writer::Unavailable.into()),
            deadline,
            Some(self.shutdown.clone()),
            move |stopped| {
                input.prepare(&*stopped).map_err(|error| {
                    if receipt_checked {
                        db::interactive::opening_authoring::InvalidSave(error.to_string()).into()
                    } else {
                        crate::optional_read::Unavailable.into()
                    }
                })
            },
        )
        .await?;
        let request = commands::OpeningSave {
            plan,
            variations,
            positions,
            destination,
            source,
            dataset,
            identity,
        };
        command_json(self.save.execute_before(request, deadline).await.map_err(ApiError)?)
    }
}

store_capability!(PreviewOpeningMiss, queries::MissRead<opening_miss::Preview>, queries::preview_opening_miss, database);

impl PreviewOpeningMiss {
    pub(super) async fn preview_opening_miss(&self, admission: crate::optional_read::Admission, input: opening_miss::Preview) -> ViewResult {
        self.0.admitted(admission, input).await.map(json_view).map_err(ApiError)
    }
}

pub(super) struct AcceptOpeningMiss {
    save: Command<Box<opening_miss::Apply>, Value>,
    receipt: queries::MissRead<(String, String)>,
    preparation: commands::OpeningMissPreparation,
    content_preparation: Arc<Semaphore>,
    shutdown: tokio::sync::watch::Receiver<bool>,
}

impl FromRef<App> for AcceptOpeningMiss {
    fn from_ref(app: &App) -> Self {
        Self {
            save: commands::apply_opening_miss(app.writer.clone()),
            receipt: queries::opening_miss_receipt(app.database.clone()),
            preparation: commands::OpeningMissPreparation::new(app.database.clone()),
            content_preparation: app.content_preparation.clone(),
            shutdown: app.shutdown.subscribe(),
        }
    }
}

impl AcceptOpeningMiss {
    pub(super) async fn accept_opening_miss(&self, command: opening_miss::Command) -> ApiResult {
        let deadline = Instant::now() + Duration::from_secs(10);
        let preparation = self.preparation.clone();
        let prepared = prepare_before(
            &self.content_preparation,
            || ApiError(writer::Unavailable.into()),
            deadline,
            Some(self.shutdown.clone()),
            move |stopped| preparation.execute(command, stopped),
        )
        .await?;
        let mut delivery = match prepared {
            opening_miss::Prepared::Replay(value) => value,
            opening_miss::Prepared::Apply(apply) => {
                self.save.execute_before(apply, deadline).await.map_err(ApiError)?
            }
        };
        // Acceptance is settled. Reauthorize the immutable receipt separately,
        // including replays and aliases of an already processed event.
        let dataset = delivery["receipt"]["dataset"].as_str().unwrap_or_default().to_owned();
        let request = delivery["request_id"].as_str().unwrap_or_default().to_owned();
        if let Err(error) = self.receipt.execute((dataset.clone(), request)).await {
            delivery["receipt"] = Value::Null;
            delivery["dataset"] = Value::String(dataset);
            delivery["code"] = Value::String(if error.is::<crate::opening_disclosure::OpeningAnswerWithheld>() {
                "opening_answer_withheld"
            } else {
                "view_unavailable"
            }.into());
        }
        Ok(Json(delivery))
    }
}

store_capability!(OpeningMissReceipt, queries::MissRead<(String, String)>, queries::opening_miss_receipt, database);

impl OpeningMissReceipt {
    pub(super) async fn opening_miss_receipt(
        &self,
        request: String,
        query: opening_miss::DatasetQuery,
    ) -> ViewResult {
        self.0
            .execute((query.dataset, request))
            .await
            .map(json_view)
            .map_err(ApiError)
    }
}

store_capability!(OpeningPriorityStatus, Query<(String, i64), Value>, queries::opening_priority_status, database);

impl OpeningPriorityStatus {
    pub(super) async fn opening_priority_status(
        &self,
        goal: i64,
        query: opening_miss::DatasetQuery,
    ) -> ViewResult {
        self.0
            .execute((query.dataset, goal))
            .await
            .map(json_view)
            .map_err(ApiError)
    }
}

store_capability!(CancelOpeningPriority, Command<(String, i64), Value>, commands::cancel_opening_priority, writer);

impl CancelOpeningPriority {
    pub(super) async fn cancel_opening_priority(
        &self,
        goal: i64,
        query: opening_miss::DatasetQuery,
    ) -> ApiResult {
        command_json(
            self.0
                .execute((query.dataset, goal))
                .await
                .map_err(ApiError)?,
        )
    }
}

store_capability!(NewOpeningSettings, Query<(), queue::NewOpeningSettings>, queries::new_opening_settings, database);

impl NewOpeningSettings {
    pub(super) async fn new_opening_settings(&self) -> ViewResult {
        self.0.execute(()).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(SaveNewOpeningSettings, Command<queue::UpdateNewOpeningSettings, queue::NewOpeningSettings>, commands::save_new_opening_settings, writer);

impl SaveNewOpeningSettings {
    pub(super) async fn save_new_opening_settings(
        &self,
        input: queue::UpdateNewOpeningSettings,
    ) -> ApiResult {
        command_json(self.0.execute(input).await.map_err(ApiError)?)
    }
}

store_capability!(LearningSettings, Query<(), crate::learning_store::Settings>, queries::learning_settings, database);
impl LearningSettings {
    pub(super) async fn read(&self) -> ViewResult {
        self.0.execute(()).await.map(json_view).map_err(ApiError)
    }
}
store_capability!(SaveLearningSettings, Command<crate::learning_store::Settings, crate::learning_store::Settings>, commands::save_learning_settings, writer);
impl SaveLearningSettings {
    pub(super) async fn save(&self, input: crate::learning_store::Settings) -> ApiResult {
        command_json(self.0.execute(input).await.map_err(ApiError)?)
    }
}

store_capability!(Tactics, queries::PersonalTactics, queries::tactics, database);

impl Tactics {
    pub(super) async fn tactics(&self, q: Page) -> ViewResult {
        self.0
            .execute(q.after, q.selected)
            .await
            .map(json_view)
            .map_err(ApiError)
    }
}

static TACTIC_PARSE: std::sync::LazyLock<Arc<Semaphore>> =
    std::sync::LazyLock::new(|| Arc::new(Semaphore::new(1)));

pub(super) async fn prepare_tactic<T: Send + 'static>(
    deadline: tokio::time::Instant,
    shutdown: Option<tokio::sync::watch::Receiver<bool>>,
    work: impl FnOnce(
        Arc<dyn Fn() -> bool + Send + Sync>,
        &std::sync::atomic::AtomicBool,
    ) -> Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    prepare_controlled_before(
        &TACTIC_PARSE,
        || {
            ApiError(
                tactic_import::Rejection::unavailable(
                    "Puzzle verification is busy or timed out. Retry the same draft.",
                )
                .into(),
            )
        },
        deadline.into_std(),
        shutdown,
        work,
    )
    .await
}

pub(super) struct SaveTactic {
    save: Command<tactic_import::Prepared, Value>,
    engine: Option<opening_engine::VerificationEndpoint>,
    shutdown: tokio::sync::watch::Receiver<bool>,
}

impl FromRef<App> for SaveTactic {
    fn from_ref(app: &App) -> Self {
        Self {
            save: commands::save_tactic(app.writer.clone()),
            engine: app.tactic_verification.clone(),
            shutdown: app.shutdown.subscribe(),
        }
    }
}

impl SaveTactic {
    pub(super) async fn save_tactic(
        &self,
        input: tactic_import::Input,
        started: Instant,
    ) -> ApiResult {
        let deadline = (started + tactic_import::VERIFICATION_TIME).into();
        let parsed = prepare_tactic(deadline, Some(self.shutdown.clone()), move |_, cancelled| {
            Ok(tactic_import::parse_before(input, true, Some(deadline.into_std()), Some(cancelled)).map_err(tactic_import::Rejection::invalid)?)
        })
        .await?;
        let decision = parsed
            .check(self.engine.as_ref(), deadline)
            .await
            .map_err(|error| ApiError(error.into()))?;
        let prepared = prepare_tactic(deadline, Some(self.shutdown.clone()), move |stopped, _| {
            Ok(parsed
                .prepared_before(decision, None, &*stopped)
                .map_err(tactic_import::Rejection::invalid)?)
        })
        .await?;
        command_json(
            self.save
                .execute_before(prepared, started + tactic_import::DELIVERY_TIME)
                .await
                .map_err(ApiError)?,
        )
    }
}

store_capability!(ApplicationContext, queries::ApplicationContextQuery, queries::application_context, database);

impl ApplicationContext {
    pub(super) async fn application_context(&self) -> Result<queries::ApplicationContextReply, ApiError> {
        self.0.read().await.map_err(ApiError)
    }
}

store_capability!(CaptureContext, Query<(), Value>, queries::capture_context, database);

impl CaptureContext {
    pub(super) async fn read(&self) -> ViewResult {
        self.0.execute(()).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(CaptureReceipt, queries::CaptureReceipt, queries::capture_receipt, database);

impl CaptureReceipt {
    pub(super) async fn capture_receipt(&self, request: String, dataset: String) -> ViewResult {
        self.0
            .recover(request, dataset)
            .await
            .map(json_view)
            .map_err(ApiError)
    }
}

pub(super) struct SavePgnCapture {
    save: Command<commands::Capture, tactic_capture::Receipt>,
    receipts: commands::CaptureReceipts,
    delivery: queries::CaptureReceipt,
    engine: Option<opening_engine::VerificationEndpoint>,
    shutdown: tokio::sync::watch::Receiver<bool>,
}

impl FromRef<App> for SavePgnCapture {
    fn from_ref(app: &App) -> Self {
        Self {
            save: commands::capture(app.writer.clone()),
            receipts: commands::CaptureReceipts::new(app.database.clone()),
            delivery: queries::capture_receipt(app.database.clone()),
            engine: app.tactic_verification.clone(),
            shutdown: app.shutdown.subscribe(),
        }
    }
}

impl SavePgnCapture {
    pub(super) async fn save_pgn_capture(
        &self,
        command: tactic_capture::Command<tactic_import::Input>,
        started: Instant,
    ) -> ViewResult {
        let dataset = command.dataset.clone();
        let delivery_deadline = started + tactic_import::DELIVERY_TIME;
        let deadline = (started + tactic_import::VERIFICATION_TIME).into();
        let receipts = self.receipts.clone();
        let pending = prepare_tactic(deadline, Some(self.shutdown.clone()), move |stopped, cancelled| {
            let key = command.key("capture-pgn-v1")?;
            if let Some(reply) = receipts.delivered_until(&key, stopped)? {
                return Ok(Err(reply));
            }
            let parsed = tactic_import::parse_before(command.input, false, Some(deadline.into_std()), Some(cancelled))
                .map_err(tactic_import::Rejection::invalid)?;
            Ok(Ok((key, parsed)))
        })
        .await?;
        let (key, parsed) = match pending {
            Ok(pending) => pending,
            Err(reply) => return Ok(json_view(self.delivery.deliver(dataset, reply, delivery_deadline).await)),
        };
        let decision = parsed
            .check(self.engine.as_ref(), deadline)
            .await
            .map_err(|error| ApiError(error.into()))?;
        let capture = prepare_tactic(deadline, Some(self.shutdown.clone()), move |stopped, _| {
            let puzzle = parsed
                .prepared_before(decision, Some(key.request()), &*stopped)
                .map_err(tactic_import::Rejection::invalid)?;
            Ok(commands::Capture {
                key,
                puzzle,
                placement: commands::CapturePlacement::Next,
                permit: None,
            })
        })
        .await?;
        let reply = self.save.execute_before(capture, delivery_deadline).await.map_err(ApiError)?;
        Ok(json_view(self.delivery.deliver(dataset, reply, delivery_deadline).await))
    }
}

pub(super) struct ReplacePersonalTactic {
    save: Command<
        (
            card_actions::TacticEditKey,
            card_actions::TacticEditChange<tactic_import::Prepared>,
        ),
        card_actions::Receipt,
    >,
    preparation: study_storage::TacticEditPreparation,
    engine: Option<opening_engine::VerificationEndpoint>,
    shutdown: tokio::sync::watch::Receiver<bool>,
}

impl FromRef<App> for ReplacePersonalTactic {
    fn from_ref(app: &App) -> Self {
        Self {
            save: study_storage::replace_tactic(app.writer.clone()),
            preparation: study_storage::TacticEditPreparation::new(app.database.clone()),
            engine: app.tactic_verification.clone(),
            shutdown: app.shutdown.subscribe(),
        }
    }
}

impl ReplacePersonalTactic {
    pub(super) async fn replace(
        &self,
        input: card_actions::TacticEdit,
        started: Instant,
    ) -> ApiResult {
        let deadline = (started + tactic_import::VERIFICATION_TIME).into();
        let preparation = self.preparation.clone();
        let prepared = prepare_tactic(deadline, Some(self.shutdown.clone()), move |stopped, cancelled| {
            preparation.prepare(input, deadline.into_std(), stopped, cancelled)
        })
        .await?;
        let (key, change) = match prepared {
            Ok(pair) => pair,
            Err(receipt) => return command_json(receipt),
        };
        let input = match change {
            card_actions::TacticEditChange::Rename { name, route } => {
                (key, card_actions::TacticEditChange::Rename { name, route })
            }
            card_actions::TacticEditChange::Replace(parsed) => {
                let decision = parsed
                    .check(self.engine.as_ref(), deadline)
                    .await
                    .map_err(|e| ApiError(e.into()))?;
                prepare_tactic(deadline, Some(self.shutdown.clone()), move |stopped, _| {
                    let prepared = parsed
                        .prepared_before(decision, Some(&key.request), &*stopped)
                        .map_err(tactic_import::Rejection::invalid)?;
                    Ok((key, card_actions::TacticEditChange::Replace(prepared)))
                })
                .await?
            }
        };
        command_json(
            self.save
                .execute_before(input, started + tactic_import::DELIVERY_TIME)
                .await
                .map_err(ApiError)?,
        )
    }
}

pub(super) struct SaveLichessCapture {
    save: Command<commands::Capture, tactic_capture::Receipt>,
    receipts: commands::CaptureReceipts,
    delivery: queries::CaptureReceipt,
    content_preparation: Arc<Semaphore>,
    shutdown: tokio::sync::watch::Receiver<bool>,
}

impl FromRef<App> for SaveLichessCapture {
    fn from_ref(app: &App) -> Self {
        Self {
            save: commands::capture(app.writer.clone()),
            receipts: commands::CaptureReceipts::new(app.database.clone()),
            delivery: queries::capture_receipt(app.database.clone()),
            content_preparation: app.content_preparation.clone(),
            shutdown: app.shutdown.subscribe(),
        }
    }
}

impl SaveLichessCapture {
    pub(super) async fn save_lichess_capture(
        &self,
        command: tactic_capture::Command<tactic_capture::LichessInput>,
    ) -> ViewResult {
        let dataset = command.dataset.clone();
        let permit = LICHESS_CAPTURE
            .try_acquire()
            .map_err(|_| ApiError(writer::Unavailable.into()))?;
        let deadline = Instant::now() + tactic_capture::LOOKUP_DEADLINE;
        let key = command.key("capture-lichess-id-v1").map_err(ApiError)?;
        let receipts = self.receipts.clone();
        let (key, reply) = prepare_before(
            &self.content_preparation,
            || ApiError(writer::Unavailable.into()),
            deadline,
            Some(self.shutdown.clone()),
            move |stopped| {
                let reply = receipts.delivered_until(&key, stopped)?;
                Ok((key, reply))
            },
        )
        .await?;
        if let Some(reply) = reply {
            drop(permit);
            return Ok(json_view(self.delivery.deliver(dataset, reply, deadline).await));
        }
        let puzzle = tokio::time::timeout_at(
            deadline.into(),
            tactic_capture::download_lichess(&command.input, key.request()),
        )
        .await
        .map_err(|_| {
            ApiError(
                tactic_capture::Rejected::Lookup("Lichess lookup timed out. Try again.".into())
                    .into(),
            )
        })?
        .map_err(ApiError)?;
        let capture = commands::Capture {
            key,
            puzzle,
            placement: commands::CapturePlacement::Backlog,
            permit: Some(permit),
        };
        let reply = self.save.execute_before(capture, deadline).await.map_err(ApiError)?;
        Ok(json_view(self.delivery.deliver(dataset, reply, deadline).await))
    }
}

store_capability!(PackIndex, Query<(), lichess_catalog::Index>, queries::pack_index, database);

impl PackIndex {
    pub(super) async fn pack_index(&self) -> ViewResult {
        self.0.execute(()).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(PackTheme, Query<(String, i64), lichess_catalog::ThemePacks>, queries::pack_theme, database);

impl PackTheme {
    pub(super) async fn pack_theme(&self, theme: String, page: PackCursor) -> ViewResult {
        self.0
            .execute((theme, page.after))
            .await
            .map(json_view)
            .map_err(ApiError)
    }
}

store_capability!(PackMembers, Query<(String, i64), lichess_catalog::Members>, queries::pack_members, database);

impl PackMembers {
    pub(super) async fn pack_members(&self, theme: String, band: i64) -> ViewResult {
        self.0
            .execute((theme, band))
            .await
            .map(json_view)
            .map_err(ApiError)
    }
}

store_capability!(PackPending, Query<i64, Vec<full_line_store::Pending>>, queries::pack_pending, database);

impl PackPending {
    pub(super) async fn pack_pending(&self, page: PackCursor) -> ViewResult {
        self.0
            .execute(page.after)
            .await
            .map(json_view)
            .map_err(ApiError)
    }
}

store_capability!(PackResume, queries::PackResume, queries::PackResume, database);

impl PackResume {
    pub(super) async fn pack_resume(&self, play: i64) -> ViewResult {
        self.0.execute(play).await.map(json_view).map_err(ApiError)
    }
}

operation_state!(PackStart { writer: writer::Writer, database: PathBuf });
impl PackStart {
    pub(super) async fn pack_start(self, input: lichess_play::Start) -> ViewResult {
        commands::pack_start(self.writer, self.database, input).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(RandomGamePuzzle, Query<crate::game_puzzles::random::Draw, crate::game_puzzles::random::Reply>, queries::random_game_puzzle, database);
impl RandomGamePuzzle {
    pub(super) async fn read(&self, input: crate::game_puzzles::random::Draw) -> ViewResult {
        self.0.execute(input).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(GamePuzzleCollection, Query<crate::game_puzzles::Browse, crate::game_puzzles::Page>, queries::game_puzzle_collection, database);
impl GamePuzzleCollection {
    pub(super) async fn read(&self, input: crate::game_puzzles::Browse) -> ViewResult {
        self.0.execute(input).await.map(json_view).map_err(ApiError)
    }
}

operation_state!(GamePuzzleStart { writer: writer::Writer, database: PathBuf });
impl GamePuzzleStart {
    pub(super) async fn start(self, input: crate::game_puzzles::Start) -> ViewResult {
        commands::game_puzzle_start(self.writer, self.database, input).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(GamePuzzleArchive, Query<queries::GamePuzzleArchiveQuery, queries::GamePuzzleArchiveStatus>, queries::game_puzzle_archive, database);
impl GamePuzzleArchive {
    pub(super) async fn read(&self, input: queries::GamePuzzleArchiveQuery) -> ViewResult {
        self.0.execute(input).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(GamePuzzleArchiveControl, Command<job_store::PuzzleArchiveControl, job_store::PuzzleArchiveReceipt>, commands::game_puzzle_archive, writer);
impl GamePuzzleArchiveControl {
    pub(super) async fn control(&self, input: job_store::PuzzleArchiveControl) -> ApiResult {
        command_json(self.0.execute(input).await.map_err(ApiError)?)
    }
}

operation_state!(PackMove { writer: writer::Writer, database: PathBuf });
impl PackMove {
    pub(super) async fn pack_move(self, input: full_line::Move) -> ViewResult {
        commands::pack_move(self.writer, self.database, input).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(PrepareBookMisses, Command<book_miss::RunCommand, Value>, commands::prepare_book_misses, writer);

impl PrepareBookMisses {
    pub(super) async fn prepare_book_misses(&self, input: book_miss::RunCommand) -> ApiResult {
        command_json(self.0.execute(input).await.map_err(ApiError)?)
    }
}

store_capability!(ApplyBookMisses, Command<book_miss::RunCommand, Value>, commands::apply_book_misses, writer);

impl ApplyBookMisses {
    pub(super) async fn apply_book_misses(&self, input: book_miss::RunCommand) -> ApiResult {
        command_json(self.0.execute(input).await.map_err(ApiError)?)
    }
}

store_capability!(BookMissStatus, queries::MissRead<book_miss::StatusQuery>, queries::book_miss_status, database);

impl BookMissStatus {
    pub(super) async fn book_miss_status(&self, input: book_miss::StatusQuery) -> ViewResult {
        self.0.execute(input).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(BookMissSettings, Query<(), Value>, queries::book_miss_settings, database);

impl BookMissSettings {
    pub(super) async fn book_miss_settings(&self) -> ViewResult {
        self.0.execute(()).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(SaveBookMissSettings, Command<book_miss::SettingsCommand, Value>, commands::save_book_miss_settings, writer);

impl SaveBookMissSettings {
    pub(super) async fn save_book_miss_settings(
        &self,
        input: book_miss::SettingsCommand,
    ) -> ApiResult {
        command_json(self.0.execute(input).await.map_err(ApiError)?)
    }
}

store_capability!(Archives, queries::GamesArchive, queries::archives, database);

impl Archives {
    pub(super) async fn archives(&self, input: games::ArchiveQuery) -> ViewResult {
        let (basis, bytes) = self.0.execute(input).await.map_err(ApiError)?;
        let mut response = bytes
            .map(json_view)
            .unwrap_or_else(|| StatusCode::NO_CONTENT.into_response());
        response.headers_mut().insert(
            "x-tempo-archive-basis",
            basis.parse().expect("archive basis is hexadecimal"),
        );
        response.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store"),
        );
        Ok(response)
    }
}

store_capability!(ForkReview, queries::ReportRead<games::fork_review::Filter, games::fork_review::Page>, queries::fork_review, database);

impl ForkReview {
    pub(super) async fn browse(&self, filter: games::fork_review::Filter) -> ViewResult {
        self.0
            .execute(filter)
            .await
            .map(json_view)
            .map_err(ApiError)
    }
}

store_capability!(TacticalTrends, Query<games::trends::Query, serde_json::Value>, queries::tactical_trends, database);
impl TacticalTrends {
    pub(super) async fn read(&self, query: games::trends::Query) -> ViewResult {
        self.0.execute(query).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(TacticalImpact, Query<games::trends::impact::Query, serde_json::Value>, queries::tactical_impact, database);
impl TacticalImpact {
    pub(super) async fn read(&self, query: games::trends::impact::Query) -> ViewResult {
        self.0.execute(query).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(TacticalOpportunities, queries::ReportRead<games::trends::Page, games::trends::Opportunities>, queries::tactical_opportunities, database);
impl TacticalOpportunities {
    pub(super) async fn read(&self, query: games::trends::Page) -> ViewResult {
        self.0.execute(query).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(MissedTactics, queries::ReportRead<games::missed_tactics::Query, games::missed_tactics::Page>, queries::missed_tactics, database);

impl MissedTactics {
    pub(super) async fn browse(&self, query: games::missed_tactics::Query) -> ViewResult {
        self.0.execute(query).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(TacticScanStatus, Query<crate::game_pipeline::TacticStatusQuery, crate::game_pipeline::TacticStatus>, queries::tactic_scan_status, database);

impl TacticScanStatus {
    pub(super) async fn read(&self, query: crate::game_pipeline::TacticStatusQuery) -> ViewResult {
        self.0.execute(query).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(BetterCaptures, queries::ReportRead<(String, games::better_captures::Query), games::better_captures::Review>, queries::better_captures, database);

impl BetterCaptures {
    pub(super) async fn read(
        &self,
        id: String,
        query: games::better_captures::Query,
    ) -> ViewResult {
        self.0
            .execute((id, query))
            .await
            .map(json_view)
            .map_err(ApiError)
    }
}

store_capability!(ReadGameNote,
    Query<(String, crate::position_notes::Key), crate::position_notes::View>,
    db::interactive::position_notes::game, database);

impl ReadGameNote {
    pub(super) async fn read(
        &self,
        dataset: String,
        key: crate::position_notes::Key,
    ) -> ViewResult {
        let bytes = self.0.execute((dataset, key)).await.map_err(ApiError)?;
        Ok(no_store_response(json_view(bytes)))
    }
}

store_capability!(ReadTacticExplanation,
    db::interactive::tactic_explanation::Read,
    db::interactive::tactic_explanation::query, database);

impl ReadTacticExplanation {
    pub(super) async fn read(self, kind: db::interactive::tactic_explanation::Kind, id: i64,
        address: db::interactive::tactic_explanation::Address) -> ViewResult {
        let bytes = self.0.execute(kind, id, address).await.map_err(ApiError)?;
        Ok(no_store_response(json_view(bytes)))
    }
}

store_capability!(ReadTacticFeedback,
    Query<(String, i64), Option<crate::game_tactic_feedback::View>>,
    db::interactive::tactic_feedback::query, database);

store_capability!(ReadTacticDemonstration,
    db::interactive::tactic_feedback::Demonstration,
    db::interactive::tactic_feedback::Demonstration, database);

impl ReadTacticDemonstration {
    pub(super) async fn read(&self, dataset: String, play: i64) -> ViewResult {
        let bytes = self.0.execute((dataset, play)).await.map_err(ApiError)?;
        Ok(no_store_response(json_view(bytes)))
    }
}

impl ReadTacticFeedback {
    pub(super) async fn read(&self, dataset: String, attempt: i64) -> ViewResult {
        let bytes = self.0.execute((dataset, attempt)).await.map_err(ApiError)?;
        Ok(no_store_response(json_view(bytes)))
    }
}

store_capability!(ReadMoveGlyphs,
    Query<db::interactive::move_glyphs::Input, Option<crate::move_glyphs::View>>,
    db::interactive::move_glyphs::query, database);

impl ReadMoveGlyphs {
    pub(super) async fn read(&self, input: db::interactive::move_glyphs::Input) -> ViewResult {
        let bytes = self.0.execute(input).await.map_err(ApiError)?;
        Ok(no_store_response(json_view(bytes)))
    }
}

store_capability!(ReadStudyNote,
    Query<(String, i64), crate::position_notes::View>,
    db::interactive::position_notes::study, database);

impl ReadStudyNote {
    pub(super) async fn read(&self, dataset: String, attempt: i64) -> ViewResult {
        let bytes = self.0.execute((dataset, attempt)).await.map_err(ApiError)?;
        Ok(no_store_response(json_view(bytes)))
    }
}

store_capability!(ReadStudyNoteAddress,
    Query<(String, i64), crate::position_notes::Key>,
    db::interactive::position_notes::study_address, database);

impl ReadStudyNoteAddress {
    pub(super) async fn read(&self, dataset: String, attempt: i64) -> ViewResult {
        let bytes = self.0.execute((dataset, attempt)).await.map_err(ApiError)?;
        Ok(no_store_response(json_view(bytes)))
    }
}

store_capability!(SaveGameNote,
    Command<(crate::position_notes::Key, crate::position_notes::Save, Instant), crate::position_notes::View>,
    db::interactive::position_notes::save, writer);

impl SaveGameNote {
    pub(super) async fn save(
        &self,
        key: crate::position_notes::Key,
        input: crate::position_notes::Save,
    ) -> ViewResult {
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        let view = self
            .0
            .execute_before((key, input, deadline), deadline)
            .await
            .map_err(ApiError)?;
        Ok(no_store_response(Json(view).into_response()))
    }
}

fn no_store_response(mut response: Response) -> Response {
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

store_capability!(ReadGame, Query<(String, games::ReplayQuery), games::Replay>, queries::read_game, database);

impl ReadGame {
    pub(super) async fn read_game(&self, id: String, query: games::ReplayQuery) -> ViewResult {
        self.0
            .execute((id, query))
            .await
            .map(json_view)
            .map_err(ApiError)
    }
}

store_capability!(FeedbackRepertoires, Query<(String, game_feedback::ChoicesQuery), game_feedback::Choices>, queries::feedback_repertoires, database);

impl FeedbackRepertoires {
    pub(super) async fn feedback_repertoires(
        &self,
        game: String,
        query: game_feedback::ChoicesQuery,
    ) -> ViewResult {
        self.0
            .execute((game, query))
            .await
            .map(json_view)
            .map_err(ApiError)
    }
}

store_capability!(FeedbackView, Query<(game_feedback::Pair, game_feedback::ReadQuery), game_feedback::View>, queries::feedback_view, database);

impl FeedbackView {
    pub(super) async fn feedback_view(
        &self,
        game: String,
        repertoire: String,
        query: game_feedback::ReadQuery,
    ) -> ViewResult {
        self.0
            .execute((game_feedback::Pair { game, repertoire }, query))
            .await
            .map(json_view)
            .map_err(ApiError)
    }
}

pub(super) struct ExplorerProvider(Option<crate::explorer_provider::Endpoint>);
impl FromRef<App> for ExplorerProvider {
    fn from_ref(app: &App) -> Self {
        Self(app.explorer.clone())
    }
}
impl ExplorerProvider {
    pub(super) async fn moves(
        self,
        input: crate::explorer_provider::Query,
        start: tokio::time::Instant,
    ) -> Result<Json<crate::explorer_provider::View>, ApiError> {
        match self.0 {
            Some(endpoint) => endpoint.moves(input, start).await.map(Json).map_err(ApiError),
            None => Ok(Json(crate::explorer_provider::View::Unavailable)),
        }
    }
    pub(super) async fn connection(
        self,
        command: Option<crate::explorer_provider::ConnectionCommand>,
    ) -> Result<Json<crate::explorer_provider::ConnectionStatus>, ApiError> {
        self.0
            .ok_or_else(|| ApiError(crate::optional_read::Unavailable.into()))?
            .connection(command)
            .await
            .map(Json)
            .map_err(ApiError)
    }
}

store_capability!(OpeningBrowser, opening_reads::Browser, opening_reads::Browser::new, database);
impl OpeningBrowser {
    pub(super) async fn book(
        &self,
        admission: crate::optional_read::Admission,
        input: crate::opening_browser::Input,
    ) -> ViewResult {
        self.0.book(admission, input).await.map(json_view).map_err(ApiError)
    }
    pub(super) async fn anchor(
        &self,
        admission: crate::optional_read::Admission,
        input: crate::opening_browser::AnchorInput,
    ) -> ViewResult {
        self.0.anchor(admission, input).await.map(json_view).map_err(ApiError)
    }
    pub(super) async fn conflict(
        &self,
        admission: crate::optional_read::Admission,
        input: crate::opening_browser::ConflictInput,
    ) -> ViewResult {
        self.0.conflict(admission, input).await.map(json_view).map_err(ApiError)
    }
}

pub(super) struct GameOpeningReview(PathBuf);

impl FromRef<App> for GameOpeningReview {
    fn from_ref(app: &App) -> Self {
        Self(app.database.clone())
    }
}

impl GameOpeningReview {
    pub(super) async fn read(
        &self,
        game: String,
        repertoire: String,
        query: crate::game_opening_review::Query,
    ) -> ViewResult {
        opening_reads::game_review(self.0.clone(), game_feedback::Pair { game, repertoire }, query).await.map(json_view).map_err(ApiError)
    }
}

pub(super) struct RequestFeedback {
    command: Command<
        (game_feedback::Pair, game_feedback::Request, jobs::Admission),
        game_feedback::Status,
    >,
    game_jobs: jobs::Admission,
}

impl FromRef<App> for RequestFeedback {
    fn from_ref(app: &App) -> Self {
        Self {
            command: commands::request_feedback(app.writer.clone()),
            game_jobs: app.game_jobs.clone(),
        }
    }
}

impl RequestFeedback {
    pub(super) async fn request_feedback(
        &self,
        game: String,
        repertoire: String,
        input: game_feedback::Request,
    ) -> ApiResult {
        command_json(
            self.command
                .execute((
                    game_feedback::Pair { game, repertoire },
                    input,
                    self.game_jobs.clone(),
                ))
                .await
                .map_err(ApiError)?,
        )
    }
}

store_capability!(JobViews, Query<(), Vec<jobs::JobView>>, queries::job_views, database);

impl JobViews {
    pub(super) async fn job_views(&self) -> ViewResult {
        self.0.execute(()).await.map(json_view).map_err(ApiError)
    }
}

pub(super) struct StartJob {
    command: Command<(jobs::StartJob, jobs::Admission), Value>,
    game_jobs: jobs::Admission,
}

impl FromRef<App> for StartJob {
    fn from_ref(app: &App) -> Self {
        Self {
            command: commands::start_job(app.writer.clone()),
            game_jobs: app.game_jobs.clone(),
        }
    }
}

impl StartJob {
    pub(super) async fn start_job(&self, input: jobs::StartJob) -> ApiResult {
        command_json(
            self.command
                .execute((input, self.game_jobs.clone()))
                .await
                .map_err(ApiError)?,
        )
    }
}

pub(super) struct UploadGames {
    command: Command<(job_store::UploadIdentity, uploads::Staged, jobs::Admission), Value>,
    receipts: commands::GameUploadReceipts,
    game_jobs: jobs::Admission,
    staging: Option<uploads::ManualStaging>,
    games_upload_staging: Arc<Semaphore>,
    games_upload_receipts: Arc<Semaphore>,
    #[cfg(test)]
    upload_decode_checkpoint: Option<Arc<dyn Fn() + Send + Sync>>,
    shutdown: tokio::sync::watch::Receiver<bool>,
}

impl FromRef<App> for UploadGames {
    fn from_ref(app: &App) -> Self {
        Self {
            command: commands::upload_games(app.writer.clone()),
            receipts: commands::GameUploadReceipts::new(app.database.clone()),
            game_jobs: app.game_jobs.clone(),
            staging: app.staging.as_ref().map(|staging| staging.manual_capability(app.writer.clone())),
            games_upload_staging: app.games_upload_staging.clone(),
            games_upload_receipts: app.games_upload_receipts.clone(),
            #[cfg(test)]
            upload_decode_checkpoint: app.upload_decode_checkpoint.clone(),
            shutdown: app.shutdown.subscribe(),
        }
    }
}

impl UploadGames {
    pub(super) async fn upload_games(&self, body: axum::body::Bytes, deadline: Instant) -> ApiResult {
        let receipts = self.receipts.clone();
        #[cfg(test)]
        let checkpoint = self.upload_decode_checkpoint.clone();
        let receipt = prepare_before(
            &self.games_upload_receipts,
            || ApiError(uploads::Unavailable.into()),
            deadline,
            Some(self.shutdown.clone()),
            move |stopped| {
                #[cfg(test)]
                let input = GamesUpload::decode(&body, &|| {
                    if let Some(checkpoint) = checkpoint.as_ref() {
                        checkpoint();
                    }
                    stopped()
                })?;
                #[cfg(not(test))]
                let input = GamesUpload::decode(&body, &*stopped)?;
                let (Some(dataset), Some(request)) = (input.dataset, input.request) else {
                    return Err(job_store::UploadIdentityRequired.into());
                };
                let identity = match job_store::UploadIdentity::new(
                    dataset, request, &input.username, &input.pgn, &*stopped,
                ) {
                    Ok(identity) => identity,
                    Err(error) => match error.downcast::<job_store::InvalidUploadPayload>() {
                        Ok(rejection) => return Err(receipts.confirm_rejection(rejection, stopped)?.into()),
                        Err(error) => return Err(error),
                    },
                };
                if let Some(receipt) = receipts.replay(&identity, stopped.clone())? {
                    return Ok(Err(receipt));
                }
                Ok(Ok((identity, input.pgn)))
            },
        )
        .await?;
        let (identity, pgn) = match receipt {
            Ok(pending) => pending,
            Err(prior) => return command_json(prior),
        };
        self.game_jobs.check().map_err(|error| ApiError(error.into()))?;
        let staging = self.staging.clone().ok_or_else(|| ApiError(jobs::WorkerUnavailable.into()))?;
        let stage_key = identity.provisional_key();
        let staged = prepare_before(
            &self.games_upload_staging,
            || ApiError(uploads::Unavailable.into()),
            deadline,
            Some(self.shutdown.clone()),
            move |stopped| staging.execute(stage_key, &pgn, deadline, stopped),
        )
        .await?;
        command_json(
            self.command
                .execute_before((identity, staged, self.game_jobs.clone()), deadline)
                .await
                .map_err(ApiError)?,
        )
    }
}

pub(super) struct RetryJob {
    command: Command<(i64, jobs::Admission), Value>,
    game_jobs: jobs::Admission,
}

impl FromRef<App> for RetryJob {
    fn from_ref(app: &App) -> Self {
        Self {
            command: commands::retry_job(app.writer.clone()),
            game_jobs: app.game_jobs.clone(),
        }
    }
}

impl RetryJob {
    pub(super) async fn retry_job(&self, id: i64) -> ApiResult {
        command_json(
            self.command
                .execute((id, self.game_jobs.clone()))
                .await
                .map_err(ApiError)?,
        )
    }
}

store_capability!(Settings, Query<(), BTreeMap<String, String>>, queries::settings, database);

impl Settings {
    pub(super) async fn settings(&self) -> ViewResult {
        self.0.execute(()).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(
    SaveSettings,
    Command<BTreeMap<String, String>, BTreeMap<String, String>>,
    commands::save_settings,
    writer
);

impl SaveSettings {
    pub(super) async fn save_settings(
        &self,
        names: std::collections::BTreeMap<String, String>,
    ) -> ApiResult {
        command_json(self.0.execute(names).await.map_err(ApiError)?)
    }
}

store_capability!(GameSyncSettings, Query<(), job_store::GameSyncSettings>, queries::game_sync_settings, database);

impl GameSyncSettings {
    pub(super) async fn game_sync_settings(&self) -> ViewResult {
        self.0.execute(()).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(SaveGameSyncSettings, Command<job_store::GameSyncSettings, job_store::GameSyncSettings>, commands::save_game_sync_settings, writer);

impl SaveGameSyncSettings {
    pub(super) async fn save_game_sync_settings(
        &self,
        settings: job_store::GameSyncSettings,
    ) -> ApiResult {
        command_json(self.0.execute(settings).await.map_err(ApiError)?)
    }
}

store_capability!(CoverageDefaultsSettings, Query<(), coverage_defaults::Settings>, queries::coverage_defaults_settings, database);

impl CoverageDefaultsSettings {
    pub(super) async fn read(&self) -> ViewResult {
        self.0.execute(()).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(SaveCoverageDefaultsSettings, Command<coverage_defaults::Change, coverage_defaults::Settings>, commands::save_coverage_defaults_settings, writer);

impl SaveCoverageDefaultsSettings {
    pub(super) async fn save(&self, settings: coverage_defaults::Change) -> ApiResult {
        command_json(self.0.execute(settings).await.map_err(ApiError)?)
    }
}

store_capability!(OpeningPlaybackSettings, Query<(), opening_playback::Settings>, queries::opening_playback_settings, database);

impl OpeningPlaybackSettings {
    pub(super) async fn read(&self) -> ViewResult {
        self.0.execute(()).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(SaveOpeningPlaybackSettings, Command<opening_playback::Settings, opening_playback::Settings>, commands::save_opening_playback_settings, writer);

impl SaveOpeningPlaybackSettings {
    pub(super) async fn save(&self, settings: opening_playback::Settings) -> ApiResult {
        command_json(self.0.execute(settings).await.map_err(ApiError)?)
    }
}

store_capability!(Current, study_storage::Query<(), Option<study::Review>>, study_storage::current, database);

impl Current {
    pub(super) async fn current(&self) -> ViewResult {
        self.0.execute(()).await.map(json_view).map_err(ApiError)
    }
}

use crate::study_card_actions as card_actions;

store_capability!(SaveMistake, study_storage::Command<crate::mistake_notes::SaveMistake, serde_json::Value>, study_storage::save_mistake, writer);
impl SaveMistake {
    pub(super) async fn apply(&self, input: crate::mistake_notes::SaveMistake) -> ApiResult {
        command_json(self.0.execute(input).await.map_err(ApiError)?)
    }
}

store_capability!(StudyCardAction, study_storage::Command<card_actions::Command, card_actions::Receipt>, study_storage::card_action, writer);
impl StudyCardAction {
    pub(super) async fn apply(&self, input: card_actions::Command) -> ApiResult {
        command_json(self.0.execute(input).await.map_err(ApiError)?)
    }
}

store_capability!(MarkedCards, study_storage::Query<card_actions::PageQuery, Vec<card_actions::Marked>>, study_storage::marked_cards, database);
impl MarkedCards {
    pub(super) async fn read(&self, input: card_actions::PageQuery) -> ViewResult {
        self.0.execute(input).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(MarkedCardDetail, study_storage::Query<card_actions::DetailQuery, card_actions::Detail>, study_storage::marked_card_detail, database);
impl MarkedCardDetail {
    pub(super) async fn read(&self, input: card_actions::DetailQuery) -> ViewResult {
        self.0.execute(input).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(TacticForEdit, study_storage::Query<card_actions::TacticEditorQuery, card_actions::TacticEditor>, study_storage::tactic_editor, database);
impl TacticForEdit {
    pub(super) async fn read(&self, input: card_actions::TacticEditorQuery) -> ViewResult {
        self.0.execute(input).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(StudyCardAnalysis, study_storage::Query<card_actions::AnalysisQuery, serde_json::Value>, study_storage::card_analysis, database);
impl StudyCardAnalysis {
    pub(super) async fn read(&self, input: card_actions::AnalysisQuery) -> ViewResult {
        self.0.execute(input).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(StudyCardNotes, study_storage::Query<card_actions::FeedbackQuery, Option<card_actions::Detail>>, study_storage::card_notes, database);
impl StudyCardNotes {
    pub(super) async fn read(&self, input: card_actions::FeedbackQuery) -> ViewResult {
        self.0.execute(input).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(OpeningLabel, study_storage::Query<crate::opening_line::RunQuery, Option<String>>, study_storage::opening_label, database);

impl OpeningLabel {
    pub(super) async fn read(&self, query: crate::opening_line::RunQuery) -> ViewResult {
        self.0.execute(query).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(TacticTitle, study_storage::Query<study_storage::TacticTitleQuery, Option<String>>, study_storage::tactic_title, database);

impl TacticTitle {
    pub(super) async fn read(&self, query: study_storage::TacticTitleQuery) -> ViewResult {
        self.0.execute(query).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(OpeningHandoff, study_storage::Query<crate::opening_line::StepQuery, bool>, study_storage::opening_handoff, database);

impl OpeningHandoff {
    pub(super) async fn read(&self, step: crate::opening_line::StepQuery) -> ViewResult {
        self.0.execute(step).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(GameDeparture, study_storage::Query<crate::opening_line::StepQuery, Option<crate::game_departure::Cue>>, study_storage::game_departure, database);
impl GameDeparture {
    pub(super) async fn read(&self, step: crate::opening_line::StepQuery) -> ViewResult {
        self.0.execute(step).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(StudyCounts, study_storage::Query<(), Option<serde_json::Value>>, study_storage::counts, database);

impl StudyCounts {
    pub(super) async fn study_counts(&self) -> ViewResult {
        self
            .0
            .execute(())
            .await
            .map(json_view)
            .map_err(ApiError)
    }
}

store_capability!(
    OpeningCorrectionCount,
    study_storage::Query<(), daily_store::game_openings::correction_count::Summary>,
    study_storage::opening_correction_count,
    database
);

impl OpeningCorrectionCount {
    pub(super) async fn read(&self) -> ViewResult {
        self.0.execute(()).await.map(json_view).map_err(ApiError)
    }
}

pub(super) struct RebuildQueue {
    command: study_storage::RebuildQueue,
    preparation: Option<tokio::sync::watch::Receiver<()>>,
}

impl FromRef<App> for RebuildQueue {
    fn from_ref(app: &App) -> Self {
        Self {
            command: study_storage::RebuildQueue::new(app.writer.clone()),
            preparation: app.study_preparation(),
        }
    }
}

impl RebuildQueue {
    pub(super) async fn start(&self, input: daily_store::rebuild::Command) -> ApiResult {
        let preparation = self.preparation.clone();
        let reply = self.command
            .execute(input, move || preparation_availability(&preparation).is_ready())
            .await
            .map_err(addition_error)?;
        command_json(reply)
    }
}

store_capability!(
    QueueRebuildStatus,
    study_storage::Query<daily_store::rebuild::Query, daily_store::rebuild::Status>,
    study_storage::rebuild_status,
    database
);

impl QueueRebuildStatus {
    pub(super) async fn read(&self, input: daily_store::rebuild::Query) -> ViewResult {
        self.0.execute(input).await.map(json_view).map_err(ApiError)
    }
}

pub(super) struct AddStudyNew {
    command: study_storage::AddNew,
    preparation: Option<tokio::sync::watch::Receiver<()>>,
}

impl FromRef<App> for AddStudyNew {
    fn from_ref(app: &App) -> Self {
        Self {
            command: study_storage::AddNew::new(app.writer.clone()),
            preparation: app.study_preparation(),
        }
    }
}

impl AddStudyNew {
    pub(super) async fn add_study_new(&self, command: daily_store::add_new::Command) -> ApiResult {
        let preparation = self.preparation.clone();
        let reply = self.command
            .execute(command, move || preparation_availability(&preparation))
            .await
            .map_err(addition_error)?;
        command_json(reply.with_preparation(preparation_availability(&self.preparation)).map_err(addition_error)?)
    }
}

pub(super) struct StudyAddNewStatus {
    query: study_storage::Query<
        (String, String, daily_store::add_new::PreparationAvailability),
        daily_store::add_new::Reply,
    >,
    preparation: Option<tokio::sync::watch::Receiver<()>>,
}

impl FromRef<App> for StudyAddNewStatus {
    fn from_ref(app: &App) -> Self {
        Self {
            query: study_storage::addition_status(app.database.clone()),
            preparation: app.study_preparation(),
        }
    }
}

impl StudyAddNewStatus {
    pub(super) async fn study_add_new_status(
        &self,
        request: String,
        dataset: String,
    ) -> ViewResult {
        self
            .query
            .execute((request, dataset, preparation_availability(&self.preparation)))
            .await
            .map_err(addition_error)
            .map(json_view)
    }
}

fn preparation_availability(
    preparation: &Option<tokio::sync::watch::Receiver<()>>,
) -> daily_store::add_new::PreparationAvailability {
    use daily_store::add_new::PreparationAvailability;
    if preparation.as_ref().is_some_and(|signal| signal.has_changed().is_err()) {
        PreparationAvailability::Unavailable
    } else {
        PreparationAvailability::Ready
    }
}

fn addition_error(error: anyhow::Error) -> ApiError {
    if error.is::<daily_store::add_new::PreparationUnavailable>() {
        ApiError(StudyPreparationUnavailable.into())
    } else {
        ApiError(error)
    }
}

store_capability!(OpeningStudyFocus, study_storage::Command<daily_store::focus::Command, daily_store::focus::Delivery>, study_storage::opening_focus, writer);
store_capability!(OpeningStudyFocusStatus, study_storage::Query<String, daily_store::focus::Status>, study_storage::opening_focus_status, database);

store_capability!(OpeningStudyFocusAvailability, study_storage::Query<String, Option<daily_store::focus::Availability>>, study_storage::opening_focus_unseen, database);

impl OpeningStudyFocusAvailability {
    pub(super) async fn status(&self, dataset: String) -> ViewResult {
        self.0
            .execute(dataset)
            .await
            .map(json_view)
            .map_err(ApiError)
    }
}

impl OpeningStudyFocus {
    pub(super) async fn change(&self, input: daily_store::focus::Command) -> ApiResult {
        command_json(self.0.execute(input).await.map_err(ApiError)?)
    }
}

impl OpeningStudyFocusStatus {
    pub(super) async fn status(&self, dataset: String) -> ViewResult {
        self.0
            .execute(dataset)
            .await
            .map(json_view)
            .map_err(ApiError)
    }
}

#[derive(Debug)]
pub(super) struct StudyPreparationUnavailable;

impl std::fmt::Display for StudyPreparationUnavailable {
    fn fmt(&self, format: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        format.write_str("Study preparation is unavailable.")
    }
}

impl std::error::Error for StudyPreparationUnavailable {}

pub(super) struct NextReview {
    command: study_storage::StudyCommand<crate::review::Selection, Option<study::Review>>,
    preparation: Option<tokio::sync::watch::Receiver<()>>,
}

impl FromRef<App> for NextReview {
    fn from_ref(app: &App) -> Self {
        Self {
            command: study_storage::next(app.writer.clone()),
            preparation: app.study_preparation(),
        }
    }
}

impl NextReview {
    pub(super) async fn next_review(
        &self,
        selection: crate::review::Selection,
    ) -> ApiResult {
        let review = self.command.execute(selection).await.map_err(|error| {
            if error.is::<crate::review::Preparing>()
                && !preparation_availability(&self.preparation).is_ready()
            {
                ApiError(StudyPreparationUnavailable.into())
            } else {
                ApiError(error)
            }
        })?;
        command_json(review)
    }
}

store_capability!(Contrast, study_storage::StudyCommand<(serde_json::Value,bool), serde_json::Value>, study_storage::contrast, writer);

operation_state!(ContrastPracticeView { database: PathBuf });

impl ContrastPracticeView {
    pub(super) async fn read(
        self,
        admission: crate::optional_read::Admission,
        input: Value,
    ) -> ViewResult {
        queries::contrast_practice_view(self.database, admission, input)
            .await
            .map(json_view)
            .map_err(ApiError)
    }
}

impl Contrast {
    pub(super) async fn apply(&self, input: serde_json::Value, practice: bool) -> ApiResult {
        command_json(self.0.execute((input, practice)).await.map_err(ApiError)?)
    }
}

operation_state!(Answer { writer: writer::Writer, database: PathBuf });
impl Answer {
    pub(super) async fn answer(self, input: study::AnswerWire) -> ViewResult {
        study_storage::answer(self.writer, self.database, input.into()).await.map(json_view).map_err(ApiError)
    }
}

pub(super) struct OpeningLineCommand(study_storage::OpeningDelivery);

impl FromRef<App> for OpeningLineCommand {
    fn from_ref(app: &App) -> Self {
        Self(study_storage::opening_line(app.writer.clone(), app.database.clone()))
    }
}

impl OpeningLineCommand {
    pub(super) async fn opening_line(&self, input: crate::opening_line::Command) -> ViewResult {
        self.0.execute(input).await.map(json_view).map_err(ApiError)
    }
}

operation_state!(StudyPuzzleMove { writer: writer::Writer, database: PathBuf });
impl StudyPuzzleMove {
    pub(super) async fn study_puzzle_move(self, input: full_line::Move) -> ViewResult {
        study_storage::puzzle_move(self.writer, self.database, input).await.map(json_view).map_err(ApiError)
    }
}

owned_operation!(ListVariantReplacements { database: PathBuf }, crate::variant_authoring::list_replacements, (variant: String, query: crate::opening_variants::ListQuery) -> ViewResult);
owned_operation!(ListOpeningVariants { database: PathBuf }, crate::opening_variants::load, (base: String, color: String, query: crate::opening_variants::ListQuery) -> ViewResult);
owned_operation!(CreateOpeningVariant { writer: writer::Writer }, crate::opening_variants::create, (input: crate::opening_variants::Create) -> ApiResult);
owned_operation!(PreviewVariantEdit { database: PathBuf }, crate::variant_authoring::preview, (admission: crate::optional_read::Admission, input: crate::variant_authoring::Preview) -> ApiResult);
owned_operation!(CompareVariantEdit { database: PathBuf, opening_engine: Option<opening_engine::Endpoint> }, crate::variant_authoring::compare, (admission: crate::optional_read::Admission, received: std::time::Instant, input: crate::variant_authoring::Compare) -> ApiResult);
owned_operation!(SaveVariantEdit { database: PathBuf, writer: writer::Writer }, crate::variant_authoring::save, (input: crate::variant_authoring::SaveDelivery) -> ApiResult);
operation_state!(CoverageGaps { database: PathBuf });

impl CoverageGaps {
    pub(super) async fn call(self, id: String, page: crate::coverage::Page) -> ViewResult {
        crate::coverage::gaps(self.database, id, page, crate::study_disclosure::withheld_opening_positions).await
    }
}
operation_state!(InspectCoverageGap { database: PathBuf });
impl InspectCoverageGap {
    pub(super) async fn call(self, id: String, address: crate::coverage::InspectGap) -> ViewResult {
        crate::coverage::inspect_gap(self.database, id, address, crate::study_disclosure::withheld_opening_positions).await
    }
}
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
    pub(super) async fn call(self, admission: crate::coverage::ScanAdmission, scan: crate::coverage::Scan) -> ApiResult {
        crate::coverage::start(self.database, self.writer, self.shutdown, admission, scan).await
    }
}

owned_operation!(PriorityGaps { database: PathBuf }, priority_gaps, (page: crate::coverage::priority::Page) -> ViewResult);
owned_operation!(InspectPriorityGap { database: PathBuf }, inspect_priority_gap, (address: crate::coverage::priority::Address) -> ViewResult);
owned_operation!(RefreshPriorityGaps { database: PathBuf, writer: writer::Writer }, crate::coverage::priority::refresh, (admission: crate::optional_read::Admission, dataset: String, received: std::time::Instant) -> ApiResult);

#[cfg(test)]
#[test]
fn nightly_coverage_waits_for_prepared_empty_order_and_recovers_an_unfinished_day() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("nightly-queue.sqlite"))?;
    let now = chrono::Utc::now().timestamp();
    let day = crate::daily_store::day_at(now)?;
    assert!(queries::nightly_gap_request(&db, day.clone())?.is_none());
    let (_stop, shutdown) = tokio::sync::watch::channel(false);
    assert!(crate::queue_store::seed_batch_until(&mut db, &shutdown)?);
    crate::daily_store::prepare_required_test_day(&mut db, now)?;
    assert_eq!(queries::nightly_gap_request(&db, day.clone())?,
        Some((crate::db::dataset(&db)?, day.clone())));
    db.execute("INSERT INTO coverage_nightly VALUES(1,?1,'preparing')", [&day])?;
    assert!(queries::nightly_gap_request(&db, day.clone())?.is_some());
    db.execute("UPDATE coverage_nightly SET status='ready'", [])?;
    assert!(queries::nightly_gap_request(&db, day.clone())?.is_none());
    db.execute("UPDATE coverage_nightly SET status='unavailable'", [])?;
    assert!(queries::nightly_gap_request(&db, day)?.is_none());
    Ok(())
}

// Polling readiness must not claim the manual refresh slot. One physical
// probe reads only the current day, nightly status, Queue publication and
// dataset identity. Its elapsed time counts toward any preparation it starts.
static NIGHTLY_PROBE: Semaphore = Semaphore::const_new(1);

async fn nightly_gap_probe(
    path: PathBuf,
    stop: tokio::sync::watch::Receiver<bool>,
    deadline: Instant,
) -> Result<Option<(String, String)>> {
    let Ok(permit) = NIGHTLY_PROBE.try_acquire() else { return Ok(None) };
    let limit = deadline.min(Instant::now() + Duration::from_secs(2));
    crate::coverage::spawn_phase("coverage-nightly-ready", permit.into(), move || {
        queries::nightly_gaps(path, stop, limit)
    })?.await?
}

pub(super) async fn nightly_priority_gaps(
    path: PathBuf, writer: writer::Writer, mut stop: tokio::sync::watch::Receiver<bool>,
) {
    while !*stop.borrow() {
        let started = Instant::now();
        let deadline = started + crate::coverage::priority::WORK_LIMIT;
        let ready = nightly_gap_probe(path.clone(), stop.clone(), deadline).await;
        if *stop.borrow() { break; }
        if let Ok(Some((dataset, day))) = ready {
            let result = crate::coverage::priority::run_nightly_until(
                path.clone(), writer.clone(), dataset, day, deadline,
            ).await;
            use tempo_activity_wire::{timing, Operation, Outcome};
            timing(Operation::NightlyGaps, if result.is_ok() { Outcome::Ok } else { Outcome::Failed }, started.elapsed());
            if let Err(error) = result {
                if !*stop.borrow() {
                    eprintln!("Nightly Priority Gaps unavailable: {error:#}");
                }
            }
        }
        tokio::select! {
            _ = stop.changed() => {}
            _ = tokio::time::sleep(std::time::Duration::from_secs(10)) => {}
        }
    }
}

#[cfg(test)]
#[test]
fn nightly_readiness_and_shutdown_survive_a_saturated_shared_pool() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("nightly-readiness.sqlite");
    let mut db = db::Database::init(&path)?;
    let (stop, shutdown) = tokio::sync::watch::channel(false);
    assert!(crate::queue_store::seed_batch_until(&mut db, &shutdown)?);
    daily_store::prepare_required_test_day(&mut db, chrono::Utc::now().timestamp())?;
    // Stop precisely when the scheduler first reaches the real nightly claim.
    // No model runs, and shutdown must also fence the in-flight transaction.
    db.update_hook(Some(move |_, _: &str, table: &str, _| {
        if table == "coverage_nightly" {
            stop.send_replace(true);
        }
    }));
    let (writer, thread) = writer::Writer::start_joinable(db, None, shutdown.clone())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all().max_blocking_threads(1).build()?;
    let result = runtime.block_on(async {
        let (release, hold) = std::sync::mpsc::channel();
        let (started, ready) = tokio::sync::oneshot::channel();
        let occupied = tokio::task::spawn_blocking(move || {
            let _ = started.send(());
            let _ = hold.recv_timeout(Duration::from_secs(5));
        });
        ready.await?;
        let outcome = tokio::time::timeout(Duration::from_secs(2), async {
            nightly_priority_gaps(path.clone(), writer.clone(), shutdown.clone()).await;
            assert!(*shutdown.borrow());
            crate::coverage::priority::drain().await;
            assert_eq!(NIGHTLY_PROBE.available_permits(), 1);
            assert!(!occupied.is_finished());
        }).await;
        release.send(())?;
        occupied.await?;
        outcome?;
        Ok::<_, anyhow::Error>(())
    });
    writer.close();
    thread.join().unwrap()?;
    result?;
    let db = db::Database::read(&path)?;
    assert_eq!(db.query_row("SELECT count(*) FROM coverage_nightly", [], |r| r.get::<_, i64>(0))?, 0);
    Ok(())
}

operation_state!(CoverageExclusions { database: PathBuf });
impl CoverageExclusions {
    pub(super) async fn call(self, query: crate::coverage::exclusion::Query) -> ViewResult {
        crate::coverage::exclusion::list(self.database, query, crate::study_disclosure::withheld_opening_positions).await
    }
}

operation_state!(ChangeCoverageExclusion { writer: writer::Writer });
impl ChangeCoverageExclusion {
    pub(super) async fn call(self, input: crate::coverage::exclusion::Command) -> ApiResult {
        crate::coverage::exclusion::apply(self.writer, input, crate::study_disclosure::withheld_opening_positions).await
    }
}

async fn priority_gaps(database: PathBuf, page: crate::coverage::priority::Page) -> ViewResult {
    crate::coverage::priority::list(database, page, crate::study_disclosure::withheld_opening_positions).await
}

async fn inspect_priority_gap(database: PathBuf, address: crate::coverage::priority::Address) -> ViewResult {
    crate::coverage::priority::inspect(database, address, crate::study_disclosure::withheld_opening_positions).await
}

operation_state!(PreviewGapEdit { database: PathBuf, content_preparation: Arc<Semaphore>, shutdown: tokio::sync::watch::Sender<bool> });

impl PreviewGapEdit {
    pub(super) async fn call(self, admission: crate::gap_edit::ReadAdmission, input: crate::gap_edit::Preview) -> ApiResult {
        crate::gap_edit::preview(self.database, self.content_preparation, self.shutdown, admission, input,
            crate::study_disclosure::withheld_opening_positions).await
    }
}
operation_state!(ReplaceGap { database: PathBuf, writer: writer::Writer, content_preparation: Arc<Semaphore> });

impl ReplaceGap {
    pub(super) async fn call(self, input: crate::gap_edit::Replace) -> ApiResult {
        crate::gap_edit::replace(self.database, self.writer, self.content_preparation, input,
            crate::study_disclosure::withheld_opening_positions).await
    }
}
operation_state!(CorrectGap { database: PathBuf, content_preparation: Arc<Semaphore>, shutdown: tokio::sync::watch::Sender<bool> });

impl CorrectGap {
    pub(super) async fn call(self, admission: crate::gap_edit::ReadAdmission, input: crate::gap_edit::Correct) -> ApiResult {
        crate::gap_edit::correct(self.database, self.content_preparation, self.shutdown, admission, input,
            crate::study_disclosure::withheld_opening_positions).await
    }
}
operation_state!(SaveGap { database: PathBuf, writer: writer::Writer, content_preparation: Arc<Semaphore> });

impl SaveGap {
    pub(super) async fn call(self, input: crate::gap_edit::Save) -> ApiResult {
        crate::gap_edit::save(self.database, self.writer, self.content_preparation, input,
            crate::study_disclosure::withheld_opening_positions).await
    }
}
owned_operation!(GapSaveProgress { database: PathBuf }, crate::gap_edit::progress, (command: String) -> ViewResult);
owned_operation!(BrowseEngineMoves { opening_engine: Option<opening_engine::Endpoint> }, crate::opening_engine::browse, (request: crate::opening_engine::BrowseRequest, received_at: tokio::time::Instant) -> ViewResult);
owned_operation!(AnalyzeThreat { opening_engine: Option<opening_engine::Endpoint> }, crate::threat_analysis::analyze, (request: crate::threat_analysis::Request, deadline: tokio::time::Instant) -> ViewResult);
pub(super) struct BrowseSimilarMoves(PathBuf);

impl FromRef<App> for BrowseSimilarMoves {
    fn from_ref(app: &App) -> Self {
        Self(app.database.clone())
    }
}

impl BrowseSimilarMoves {
    pub(super) async fn call(
        self,
        admission: crate::optional_read::Admission,
        request: crate::repertoire_similarity::BrowseRequest,
    ) -> ViewResult {
        read_similar_openings(self.0, admission, request).await
    }
}

pub(crate) async fn read_similar_openings(
    database: PathBuf,
    admission: crate::optional_read::Admission,
    request: crate::repertoire_similarity::BrowseRequest,
) -> ViewResult {
    opening_reads::similar(database, admission, request).await.map(json_view).map_err(ApiError)
}


pub(super) struct OpeningPositionReply(PathBuf);

impl FromRef<App> for OpeningPositionReply {
    fn from_ref(app: &App) -> Self {
        Self(app.database.clone())
    }
}

impl OpeningPositionReply {
    pub(super) async fn call(
        self,
        admission: crate::optional_read::Admission,
        request: crate::repertoire_similarity::PositionReplyRequest,
    ) -> ViewResult {
        opening_reads::position_reply(self.0, admission, request).await.map(json_view).map_err(ApiError)
    }
}

owned_operation!(RepertoireReviewDisclosure { database: PathBuf }, crate::repertoire_consistency::disclosure, () -> ViewResult);
owned_operation!(RepertoireReviewScan { database: PathBuf }, crate::repertoire_consistency::scan, (admission: crate::optional_read::Admission, request: crate::repertoire_consistency::ScanRequest) -> ViewResult);
owned_operation!(RepertoireReviewOffers { database: PathBuf }, crate::repertoire_consistency::offers, (admission: crate::optional_read::Admission, request: crate::repertoire_consistency::OffersRequest) -> ViewResult);
owned_operation!(RepertoireReviewRoutes { database: PathBuf }, crate::repertoire_consistency::routes, (admission: crate::optional_read::Admission, address: crate::repertoire_consistency::Address) -> ViewResult);
owned_operation!(RepertoireReviewEngine { database: PathBuf, opening_engine: Option<opening_engine::Endpoint> }, crate::repertoire_consistency::analyze, (admission: crate::repertoire_consistency::ComparisonTurn, address: crate::repertoire_consistency::Address) -> ViewResult);
owned_operation!(RepertoireReplyComparison { database: PathBuf, opening_engine: Option<opening_engine::Endpoint> }, compare_published_replies, (admission: crate::repertoire_consistency::ComparisonTurn, input: crate::repertoire_consistency::CompareTargets) -> ViewResult);
pub(crate) async fn compare_published_replies(
    database: PathBuf,
    engine: Option<crate::opening_engine::Endpoint>,
    turn: crate::repertoire_consistency::ComparisonTurn,
    input: crate::repertoire_consistency::CompareTargets,
) -> ViewResult {
    crate::repertoire_consistency::compare_published(database, engine, turn, input).await
}

owned_operation!(RepertoireReviewPreview { database: PathBuf }, crate::repertoire_consistency::preview, (admission: crate::optional_read::Admission, edit: crate::repertoire_consistency::Edit) -> ViewResult);
owned_operation!(RepertoireReviewSave { database: PathBuf, writer: writer::Writer }, crate::repertoire_consistency::save, (input: crate::repertoire_consistency::Confirm) -> ApiResult);

pub(super) struct OpeningPatterns {
    patterns: opening_reads::Patterns,
    worker: Option<crate::opening_patterns::Wake>,
}

impl FromRef<App> for OpeningPatterns {
    fn from_ref(app: &App) -> Self {
        Self {
            patterns: opening_reads::Patterns::new(app.database.clone()),
            worker: app.opening_patterns.clone(),
        }
    }
}

impl OpeningPatterns {
    pub(super) async fn prepare(&self, admission: crate::optional_read::Admission, scope: crate::opening_patterns::Scope) -> ApiResult {
        let worker = self
            .worker
            .as_ref()
            .ok_or(crate::optional_read::Unavailable)
            .map_err(|error| ApiError(error.into()))?;
        let deadline = admission.expires_at();
        self.patterns.verify(admission, scope.clone()).await.map_err(ApiError)?;
        if Instant::now() >= deadline {
            return Err(ApiError(crate::optional_read::Unavailable.into()));
        }
        worker.admit(scope).map_err(ApiError)?;
        Ok(Json(serde_json::json!({"status":"preparing"})))
    }

    pub(super) async fn read(&self, query: crate::opening_patterns::Query) -> ViewResult {
        self.patterns.read(query).await.map(json_view).map_err(ApiError)
    }
}

operation_state!(AnswerCorrection { writer: writer::Writer, database: PathBuf });
impl AnswerCorrection {
    pub(super) async fn call(self, input: crate::tactic_correction::Command) -> ViewResult {
        study_storage::answer_correction(self.writer, self.database, input).await.map(json_view).map_err(ApiError)
    }
}
operation_state!(StudyCorrection { writer: writer::Writer, database: PathBuf });
impl StudyCorrection {
    pub(super) async fn call(self, input: crate::tactic_correction::Command) -> ViewResult {
        study_storage::study_correction(self.writer, self.database, input).await.map(json_view).map_err(ApiError)
    }
}
operation_state!(PracticeCorrection { writer: writer::Writer, database: PathBuf });
impl PracticeCorrection {
    pub(super) async fn call(self, input: crate::tactic_correction::Command) -> ViewResult {
        study_storage::practice_correction(self.writer, self.database, input).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(Mistake, study_storage::Query<crate::opening_line::StepQuery, serde_json::Value>, study_storage::mistake, database);
impl Mistake {
    pub(super) async fn read(&self, input: crate::opening_line::StepQuery) -> ViewResult {
        self.0.execute(input).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(BrowseMistake, study_storage::Query<crate::mistake_notes::BrowseMistake, serde_json::Value>, study_storage::browse_mistake, database);
impl BrowseMistake {
    pub(super) async fn read(&self, input: crate::mistake_notes::BrowseMistake) -> ViewResult {
        self.0.execute(input).await.map(json_view).map_err(ApiError)
    }
}

impl Runtime {
    pub(super) fn note_receive(&self) -> Arc<Semaphore> {
        self.note_receive.clone()
    }
}

store_capability!(ExportMistakeNotes, study_storage::Query<crate::repertoire_notes::Scope, serde_json::Value>, study_storage::export_mistake_notes, database);
impl ExportMistakeNotes {
    pub(super) async fn read(&self, input: crate::repertoire_notes::Scope) -> ViewResult {
        self.0.execute(input).await.map(json_view).map_err(ApiError)
    }
}

store_capability!(ImportMistakeNotes, study_storage::Command<crate::repertoire_notes::Import, serde_json::Value>, study_storage::import_mistake_notes, writer);
impl ImportMistakeNotes {
    pub(super) async fn apply(&self, input: crate::repertoire_notes::Import, deadline: std::time::Instant) -> ApiResult {
        command_json(self.0.execute_before(input, deadline).await.map_err(ApiError)?)
    }
}

store_capability!(PreviewMistakeNotes, study_storage::Query<crate::repertoire_notes::Preview, serde_json::Value>, study_storage::preview_mistake_notes, database);
impl PreviewMistakeNotes {
    pub(super) async fn read(&self, input: crate::repertoire_notes::Preview) -> ViewResult {
        self.0.execute(input).await.map(json_view).map_err(ApiError)
    }
}
