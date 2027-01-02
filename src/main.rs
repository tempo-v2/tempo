mod activity;
mod application;
mod book_miss;
mod capture_publication;
mod card_revision;
mod catalog;
mod chess;
mod command_delivery;
mod http_result;
mod http_drill;
mod coverage;
mod daily_forecast;
mod daily_openings;
mod daily_plan;
mod daily_store;
mod db;
mod drill;
mod drill_miss;
mod practice;
mod drill_routes;
mod drill_signals;
mod explorer_provider;
mod full_line;
mod full_line_store;
mod tactic_correction;
mod tactic_family;
mod lesson_analysis;
mod tactic_lesson;
mod game_departure;
mod game_feedback;
mod game_ir;
mod game_mates;
mod game_puzzles;
mod game_opening_review;
mod game_payload_migration;
mod game_payload_store;
mod game_pipeline;
mod game_tactics_cutoff;
mod games;
mod gap_edit;
mod gap_pgn;
mod http_analysis;
mod http_paste;
mod job_store;
mod jobs;
mod json_view;
mod learning;
mod learning_store;
mod lichess_catalog;
mod lichess_play;
mod maia_model;
mod maintenance_pacing;
mod opening_book;
mod paste_book;
mod paste_engine;
mod paste_review;
mod opening_browser;
mod opening_edges;
mod opening_disclosure;
mod opening_catalog;
mod opening_edit;
mod opening_engine;
mod threat_analysis;
mod opening_line;
mod repertoire_notes;
mod mistake_notes;
mod opening_retry;
mod capture_recall;
mod opening_learning_store;
mod opening_maia;
mod spar;
mod spar_analysis;
mod opening_patterns;
mod opening_study_branches;
mod study_marks;
use opening_study as opening_session;
mod game_tactic_feedback;
mod game_tactic_publication;
mod game_tactic_reconcile;
#[cfg(test)]
mod game_tactic_integration;
mod move_glyph_batch;
mod move_glyphs;
mod evaluation;
mod tactical_impact_worker;
mod exchange_verification;
mod opening_miss;
mod coverage_defaults;
mod opening_playback;
mod opening_priority;
mod opening_rank;
mod opening_replacement;
mod opening_reply_edit;
mod opening_reply_job;
mod opening_variants;
mod optional_read;
mod position_notes;
mod private_web;
mod providers;
mod queue;
mod queue_projection;
mod queue_store;
mod repertoire_consistency;
mod repertoire_similarity;
mod review;
mod scanner;
mod contrast;
mod contrast_content;
mod contrast_queue;
mod contrast_learning;
mod contrast_discovery;
mod study;
mod study_card_actions;
mod study_disclosure;
mod study_store;
mod tactic_audit;
mod tactic_depth_benchmark;
mod tactic_capture;
mod tactic_evidence;
mod tactic_import;
mod tactic_qualification;
mod tactic_worker_protocol;
mod tactic_worker_socket;
mod stockfish_cache;
mod uploads;
mod variant_authoring;
mod writer;

use anyhow::{Context, Result, ensure};
use application::{App, Runtime, requests::{PackCursor, Page, SaveOpening}};
use http_result::{ApiError, ApiResult, ViewResult};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Extension, FromRequest, Path as UrlPath, Query, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
#[cfg(test)]
use db::Database;
use fs2::FileExt;
#[cfg(test)]
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs::OpenOptions,
    io::{self, Read},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Semaphore, SemaphorePermit};
use tower_http::services::{ServeDir, ServeFile};

impl ApiError {
    fn read_error_response(&self, status: StatusCode, body: Value) -> Response {
        let mut response = (status, Json(body)).into_response();
        if let Some(diagnostic) = self.0.downcast_ref::<optional_read::ReadDiagnostic>()
            && let Ok(value) = axum::http::HeaderValue::from_str(&diagnostic.to_string())
        {
            response
                .headers_mut()
                .insert("x-tempo-read-diagnostic", value);
        }
        response
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if let Some(rejection) = self.0.downcast_ref::<axum::extract::rejection::JsonRejection>() {
            return (rejection.status(), rejection.body_text()).into_response();
        }
        if let Some(error) = self.0.downcast_ref::<repertoire_notes::Rejected>() {
            return (StatusCode::CONFLICT, Json(json!({
                "code":"mistake_import_rejected", "error":error.to_string()
            }))).into_response();
        }
        if let Some(conflict) = self.0.downcast_ref::<learning_store::SettingsConflict>() {
            return (StatusCode::CONFLICT, Json(json!({
                "code":conflict.code(), "error":conflict.to_string()
            }))).into_response();
        }
        if let Some(conflict) = self.0.downcast_ref::<queue_store::SettingsConflict>() {
            return (StatusCode::CONFLICT, Json(json!({
                "code":"daily_queue_settings_conflict", "error":conflict.to_string(), "current":conflict.0
            }))).into_response();
        }
        if let Some(error) = self.0.downcast_ref::<study_card_actions::Rejected>() {
            let (activity, authorization) = match error {
                study_card_actions::Rejected::Blind(activity, token) => {
                    (Some(activity), token.as_deref())
                }
                _ => (None, None),
            };
            let status = match error {
                study_card_actions::Rejected::Invalid => StatusCode::BAD_REQUEST,
                _ => StatusCode::CONFLICT,
            };
            return (
                status,
                Json(json!({"code":error.code(),"error":error.to_string(),"activity":activity,"authorization":authorization})),
            )
                .into_response();
        }
        if let Some(error) = self.0.downcast_ref::<position_notes::Error>() {
            let (status, code) = match error {
                position_notes::Error::Invalid => (StatusCode::BAD_REQUEST, "note_invalid"),
                position_notes::Error::Missing => (StatusCode::NOT_FOUND, "note_missing"),
                position_notes::Error::Conflict => (StatusCode::CONFLICT, "note_conflict"),
            };
            return (
                status,
                Json(json!({"code":code, "error":error.to_string()})),
            )
                .into_response();
        }
        if let Some(e) = self.0.downcast_ref::<drill::Conflict>() {
            return (
                StatusCode::CONFLICT,
                Json(json!({"code":e.code(), "error":e.to_string()})),
            )
                .into_response();
        }
        if self.0.is::<opening_line::ContextUnavailable>() {
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "code":"opening_context_unavailable", "error":self.0.to_string()
                })),
            )
                .into_response();
        }
        if let Some(error) = self.0.downcast_ref::<book_miss::Conflict>() {
            return (
                StatusCode::CONFLICT,
                Json(json!({"code":error.0,"error":error.to_string()})),
            )
                .into_response();
        }
        if let Some(error) = self.0.downcast_ref::<opening_miss::Rejected>() {
            use opening_miss::Rejected::*;
            let status = match error {
                Invalid => StatusCode::BAD_REQUEST,
                Missing => StatusCode::NOT_FOUND,
                _ => StatusCode::CONFLICT,
            };
            return (
                status,
                Json(json!({"code":error.code(),"error":error.to_string()})),
            )
                .into_response();
        }
        if let Some(error) = self.0.downcast_ref::<game_feedback::MissError>() {
            use game_feedback::MissError::*;
            let (status, code) = match error {
                InvalidScope => (StatusCode::UNPROCESSABLE_ENTITY, "invalid_game_repertoire"),
                InvalidDecision => (StatusCode::UNPROCESSABLE_ENTITY, "invalid_miss_decision"),
                StaleReport => (StatusCode::CONFLICT, "stale_comparison"),
            };
            return (status, Json(json!({"code":code,"error":error.to_string()}))).into_response();
        }
        if let Some(error) = self.0.downcast_ref::<tactic_import::Rejection>() {
            use tactic_import::Verdict::*;
            let status = match error.verdict {
                InvalidSolution => StatusCode::BAD_REQUEST,
                Inconclusive | SetupMismatch => StatusCode::UNPROCESSABLE_ENTITY,
                Unavailable => StatusCode::SERVICE_UNAVAILABLE,
                Verified => unreachable!("verified is not a rejection"),
            };
            return (
                status,
                Json(json!({
                    "code": error.code(), "error": error.reason, "verification": error
                })),
            )
                .into_response();
        }
        if self.0.is::<catalog::RetiredTactic>() {
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "code": "capture_retired", "error": self.0.to_string()
                })),
            )
                .into_response();
        }
        if self.0.is::<catalog::AuthoredTacticConflict>() {
            return (
                StatusCode::CONFLICT,
                Json(json!({"code":"capture_identity_conflict","error":self.0.to_string()})),
            )
                .into_response();
        }
        if let Some(error) = self.0.downcast_ref::<tactic_capture::Rejected>() {
            use tactic_capture::Rejected::*;
            let (status, code) = match error {
                Invalid(_) => (StatusCode::BAD_REQUEST, "capture_invalid"),
                Lookup(_) => (StatusCode::BAD_GATEWAY, "capture_lookup_failed"),
                Dataset => (StatusCode::CONFLICT, "capture_dataset_changed"),
                Conflict => (StatusCode::CONFLICT, "capture_conflict"),
            };
            return (status, Json(json!({"code":code,"error":error.to_string()}))).into_response();
        }
        if let Some(error) = self.0.downcast_ref::<repertoire_similarity::Error>() {
            use repertoire_similarity::Error::*;
            let (status, message) = match error {
                InvalidRequest => (StatusCode::BAD_REQUEST, "Invalid position or repertoire."),
                InvalidSnapshot => (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "The saved repertoire could not be read.",
                ),
                WorkLimit => (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "This repertoire exceeds the similarity search limit.",
                ),
                Unavailable => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Similar moves are temporarily unavailable.",
                ),
            };
            return (status, Json(json!({"code":error,"error":message}))).into_response();
        }

        if self.0.is::<contrast::Conflict>() {
            return (StatusCode::CONFLICT, Json(json!({"code":"stale_contrast","error":self.0.to_string()}))).into_response();
        }
        if let Some(error) = self.0.downcast_ref::<repertoire_consistency::Rejected>() {
            use repertoire_consistency::Rejected::*;
            let (status, code) = match error {
                Invalid => (StatusCode::BAD_REQUEST, "invalid_repertoire_review"),
                Stale => (StatusCode::CONFLICT, "stale_repertoire_review"),
                Withheld => (StatusCode::CONFLICT, "repertoire_reply_withheld"),
            };
            return (status, Json(json!({"code":code,"error":error.to_string()}))).into_response();
        }
        if let Some(error) = self
            .0
            .downcast_ref::<db::interactive::opening_authoring::InvalidSave>()
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"code":"invalid_opening_save","error":error.to_string()})),
            )
                .into_response();
        }
        if let Some(error) = self.0.downcast_ref::<opening_replacement::EditRejected>() {
            let (status, code) = match error {
                opening_replacement::EditRejected::OtherDataset => {
                    (StatusCode::CONFLICT, "other_opening_dataset")
                }
                opening_replacement::EditRejected::Invalid(_) => {
                    (StatusCode::BAD_REQUEST, "invalid_opening_edit")
                }
                opening_replacement::EditRejected::Stale => (StatusCode::CONFLICT, "stale_opening_edit"),
                opening_replacement::EditRejected::Superseded => {
                    (StatusCode::CONFLICT, "superseded_opening_edit")
                }
                opening_replacement::EditRejected::OverBudget => {
                    (StatusCode::PAYLOAD_TOO_LARGE, "opening_edit_over_budget")
                }
            };
            return (status, Json(json!({"code":code,"error":error.to_string()}))).into_response();
        }
        if self.0.is::<opening_variants::UnownedScope>() {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"code":"unowned_variant_scope","error":self.0.to_string()})),
            )
                .into_response();
        }
        if self.0.is::<opening_variants::DatasetChanged>() {
            return (
                StatusCode::CONFLICT,
                Json(json!({"code":"variant_dataset_changed","error":self.0.to_string()})),
            )
                .into_response();
        }
        if self.0.is::<catalog::Stale>() {
            return (
                StatusCode::CONFLICT,
                Json(json!({"code":"stale_gap","error":self.0.to_string()})),
            )
                .into_response();
        }
        if let Some(error) = self.0.downcast_ref::<coverage::exclusion::Rejected>() {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"code":"coverage_exclusion_rejected","error":error.to_string()})),
            )
                .into_response();
        }
        if let Some(error) = self.0.downcast_ref::<coverage::ScanFailure>() {
            return (
                error.status(),
                Json(json!({"code":error,"error":error.to_string()})),
            )
                .into_response();
        }
        if self.0.is::<coverage::SupersededModel>() {
            return (
                StatusCode::CONFLICT,
                Json(json!({"code":"coverage_model_superseded","error":self.0.to_string()})),
            )
                .into_response();
        }
        if self.0.is::<gap_edit::Interrupted>() {
            return (
                StatusCode::CONFLICT,
                Json(json!({"code":"gap_save_interrupted","error":self.0.to_string()})),
            )
                .into_response();
        }
        if let Some(error) = self
            .0
            .downcast_ref::<opening_replacement::PreviewUnavailable>()
        {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "code":"replacement_preview_unavailable", "reason":error.reason(), "error":error.to_string()
                })),
            ).into_response();
        }
        if self.0.is::<opening_replacement::SourceWouldDisappear>() {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"code":"review_source_would_disappear","error":self.0.to_string()})),
            )
                .into_response();
        }
        if self.0.is::<opening_replacement::OverBudget>() {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({"code":"replacement_over_budget","error":self.0.to_string()})),
            )
                .into_response();
        }
        if self.0.is::<catalog::OverBudget>() {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({
                    "code":"content_over_budget", "error":self.0.to_string()
                })),
            )
                .into_response();
        }
        if self.0.is::<application::StudyPreparationUnavailable>() {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "code":"study_preparation_unavailable", "error":self.0.to_string()
                })),
            )
                .into_response();
        }
        if self.0.is::<review::Preparing>() {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Extension(tempo_activity_wire::Outcome::Handled),
                Json(json!({
                    "code":"study_preparing", "error":self.0.to_string()
                })),
            )
                .into_response();
        }
        if self.0.is::<games::trends::RevisionChanged>() {
            return (StatusCode::CONFLICT, Json(json!({
                "code":"trend_revision_changed","error":self.0.to_string()
            }))).into_response();
        }
        if self.0.is::<games::DatasetChanged>() || self.0.is::<job_store::UploadDatasetChanged>() {
            return (
                StatusCode::CONFLICT,
                Json(json!({"code":"game_dataset_changed","error":self.0.to_string()})),
            )
                .into_response();
        }
        if self.0.is::<explorer_provider::ProfileChanged>() {
            return (
                StatusCode::CONFLICT,
                Json(json!({"code":"explorer_profile_changed", "error":self.0.to_string()})),
            )
                .into_response();
        }
        let unavailable = self
            .0
            .downcast_ref::<optional_read::Unavailable>()
            .map(ToString::to_string)
            .or_else(|| {
                self.0
                    .downcast_ref::<catalog::RouteUnavailable>()
                    .map(ToString::to_string)
            });
        if let Some(unavailable) = unavailable {
            return self.read_error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"code":"view_unavailable","error":unavailable}),
            );
        }
        if self.0.is::<writer::Unavailable>() {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Extension(tempo_activity_wire::Outcome::Busy),
                Json(json!({
                    "code":"writer_busy", "error":self.0.to_string()
                })),
            )
                .into_response();
        }
        if self.0.is::<game_feedback::QueueFull>() {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"code":"comparison_queue_full","error":self.0.to_string()})),
            )
                .into_response();
        }
        if self.0.is::<job_store::UploadIdentityRequired>() {
            return (StatusCode::BAD_REQUEST, Json(json!({
                "code":"game_upload_identity_required", "error":self.0.to_string()
            }))).into_response();
        }
        if self.0.is::<job_store::UploadConflict>() {
            return (StatusCode::CONFLICT, Json(json!({
                "code":"game_upload_conflict", "error":self.0.to_string()
            }))).into_response();
        }
        if let Some(rejection) = self.0.downcast_ref::<job_store::ConfirmedUploadRejection>() {
            return (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({
                "code":"game_upload_payload_rejected", "error":rejection.to_string(),
                "dataset":rejection.dataset(), "request":rejection.request(),
            }))).into_response();
        }
        if self.0.is::<jobs::WorkerUnavailable>() {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"code":"games_worker_unavailable","error":self.0.to_string()})),
            )
                .into_response();
        }
        if self.0.is::<uploads::Unavailable>() {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"code":"staging_unavailable","error":self.0.to_string()})),
            )
                .into_response();
        }
        if self.0.is::<daily_store::focus::SelectionChanged>() {
            return (
                StatusCode::CONFLICT,
                Json(json!({"code":"focus_changed","error":self.0.to_string()})),
            )
                .into_response();
        }
        if self.0.is::<db::DatasetMismatch>() {
            return (
                StatusCode::CONFLICT,
                Json(json!({"code":"stale_dataset","error":"The Study dataset changed."})),
            )
                .into_response();
        }
        if let Some(error) = self.0.downcast_ref::<study::Conflict>() {
            return (
                StatusCode::CONFLICT,
                Json(json!({"code":error.code(),"error":error.to_string()})),
            )
                .into_response();
        }
        if self.0.is::<study_disclosure::OpeningAnswerWithheld>() || self.0.is::<contrast::Withheld>() {
            return (
                StatusCode::CONFLICT,
                Json(json!({"code":"opening_answer_withheld","error":self.0.to_string()})),
            )
                .into_response();
        }
        if let Some(conflict) = self.0.downcast_ref::<catalog::OpeningConflict>() {
            let mut reply = json!({"code":"opening_reply_conflict","error":conflict.to_string()});
            if let Some(replies) = &conflict.replies {
                reply["replies"] = json!(replies);
            }
            return (StatusCode::CONFLICT, Json(reply)).into_response();
        }
        if self.0.is::<gap_edit::Conflicts>() {
            return (
                StatusCode::CONFLICT,
                Json(json!({"code":"opening_reply_conflict","error":self.0.to_string()})),
            )
                .into_response();
        }
        let status = if self.0.downcast_ref::<rusqlite::Error>().is_some() {
            if !self.0.is::<optional_read::ReadDiagnostic>() {
                eprintln!("Tempo database operation failed: {:#}", self.0);
            }
            StatusCode::INTERNAL_SERVER_ERROR
        } else {
            StatusCode::BAD_REQUEST
        };
        let message = if status.is_server_error() {
            "The database operation failed. Try again.".into()
        } else {
            self.0.to_string()
        };
        self.read_error_response(status, json!({"error":message}))
    }
}

#[derive(Default, Deserialize)]
struct RepertoirePage {
    dataset: Option<String>,
    learner_color: Option<String>,
    #[serde(default)]
    after: String,
    #[serde(default)]
    color: String,
}

#[derive(Deserialize)]
struct RepertoireNameQuery {
    dataset: Option<String>,
}

#[derive(Deserialize)]
struct RepertoireLinesPage {
    dataset: String,
    #[serde(default)]
    after: String,
    disclosure_basis: Option<String>,
}

async fn repertoires(
    State(api): State<application::Repertoires>,
    Query(page): Query<RepertoirePage>,
) -> ViewResult {
    let selection = match page.learner_color.as_deref() {
        Some(color) => {
            use pgn_reader::shakmaty::Color;
            let color = match color {
                "white" => Color::White,
                "black" => Color::Black,
                _ => return Err(ApiError(anyhow::anyhow!("Invalid practice color"))),
            };
            catalog::RepertoireSelection::LearnerColor {
                after: page.after,
                color,
            }
        }
        None => catalog::RepertoireSelection::All {
            after: page.after,
            after_color: page.color,
        },
    };
    api.repertoires(selection, page.dataset).await
}

async fn repertoire(
    State(api): State<application::Repertoire>,
    UrlPath((id, color)): UrlPath<(String, String)>,
    Query(query): Query<RepertoireNameQuery>,
) -> ViewResult {
    api.repertoire(id, color, query.dataset).await
}

async fn repertoire_lines(
    State(api): State<application::RepertoireLines>,
    UrlPath((id, color)): UrlPath<(String, String)>,
    Query(page): Query<RepertoireLinesPage>,
) -> ViewResult {
    api.lines(id, color, page.dataset, page.after, page.disclosure_basis)
        .await
}

async fn rename_repertoire(
    State(api): State<application::RenameRepertoire>,
    UrlPath((id, color)): UrlPath<(String, String)>,
    Json(input): Json<catalog::RenameRepertoire>,
) -> ApiResult {
    api.rename(id, color, input).await
}

async fn opening_for_edit(
    State(api): State<application::OpeningForEdit>,
    Query(input): Query<opening_edit::Locate>,
) -> ViewResult {
    api.locate(input).await
}

async fn edit_opening(
    State(api): State<application::EditOpeningOperation>,
    Json(input): Json<application::OpeningEditInput>,
) -> std::result::Result<Response, ApiError> {
    api.edit_opening(input).await
}

async fn preview_opening_branch(
    State(api): State<application::PreviewOpeningBranch>,
    request: Request,
) -> Response {
    // Reserve the only physical lane before reading even the first body frame.
    let deadline = Instant::now() + Duration::from_secs(10);
    let admission = match optional_read::Admission::new(optional_read::Reader::OpeningBranchPreview, deadline) {
        Ok(admission) => admission,
        Err(error) => return ApiError(error).into_response(),
    };
    match tokio::time::timeout_at(deadline.into(), Json::from_request(request, &())).await {
        Ok(Ok(Json(input))) => api.read(admission, input).await.into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => ApiError(optional_read::Unavailable.into()).into_response(),
    }
}

async fn preview_opening_removal(
    State(api): State<application::PreviewOpeningRemoval>,
    Query(input): Query<opening_reply_edit::RemoveQuery>,
) -> ViewResult {
    api.read(input).await
}

async fn preview_opening_replacement(
    State(api): State<application::PreviewOpeningReplacement>,
    request: Request,
) -> Result<Response, Response> {
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let reader = optional_read::Reader::OpeningRemovalPreview;
    let (admission, input) = http_analysis::admitted_read_input(request, reader, deadline).await?;
    Ok(api.read(admission, input).await.into_response())
}

async fn opening_edit_status(
    State(api): State<application::OpeningEditStatus>,
    Query(input): Query<opening_reply_job::Lookup>,
) -> ViewResult {
    api.read(input).await
}

async fn save_opening(
    State(api): State<application::SaveOpeningOperation>,
    Json(input): Json<SaveOpening>,
) -> ApiResult {
    api.save_opening(input).await
}

#[derive(Deserialize)]
struct PgnInput {
    pgn: String,
    #[serde(default)]
    variations: bool,
    #[serde(default)]
    collection: bool,
}

static GAME_PREVIEW: Semaphore = Semaphore::const_new(1);
const GAME_PREVIEW_LIMIT: usize = PGN_BODY_LIMIT;
static OPENING_PREVIEW: Semaphore = Semaphore::const_new(1);
static TACTIC_IMPORT_PREVIEW: Semaphore = Semaphore::const_new(1);
const PGN_DEADLINE: Duration = Duration::from_secs(10);
const PGN_BODY_LIMIT: usize = 128 * 1024 * 1024 + 4096;
const TACTIC_PGN_BODY_LIMIT: usize = PGN_BODY_LIMIT;

async fn preview_opening(request: Request) -> Response {
    preview_one_pgn(request, false).await
}

async fn preview_game(request: Request) -> Response {
    preview_one_pgn(request, true).await
}

async fn preview_one_pgn(request: Request, game_review: bool) -> Response {
    let (slot, limit) = if game_review {
        (&GAME_PREVIEW, GAME_PREVIEW_LIMIT)
    } else {
        (&OPENING_PREVIEW, PGN_BODY_LIMIT)
    };
    let shutdown = request.extensions().get::<PreviewShutdown>().cloned();
    let deadline = Instant::now() + PGN_DEADLINE;
    let Ok(permit) = slot.try_acquire() else {
        return ApiError(optional_read::Unavailable.into()).into_response();
    };
    let request = match buffer_pgn_with_limit(request, deadline, limit).await {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    let runtime = tokio::runtime::Handle::current();
    let reply = run_preview(permit, deadline, shutdown, move |cancelled| {
        // The bounded body is already in memory. Decode it on the preview worker.
        let Json(input) = match runtime.block_on(Json::<PgnInput>::from_request(request, &())) {
            Ok(input) => input,
            Err(error) => return Ok(error.into_response()),
        };
        ensure!(!input.pgn.trim().is_empty(), "enter a PGN");
        let reader = PreviewInput { bytes: input.pgn.as_bytes(), deadline, cancelled: Some(cancelled) };
        if game_review {
            let game = chess::preview_game(reader)?;
            ensure!(!game.main.moves.is_empty(), "Expected a game with moves.");
            let name = |key| game.tags.get(key).filter(|name| name.len() <= 256);
            return Ok(Json(json!({"route": game.main, "white": name("White"), "black": name("Black")})).into_response());
        }
        if input.collection {
            let routes = chess::opening_collection(reader)?;
            return Ok(Json(json!({"routes":routes})).into_response());
        }
        if input.variations {
            let parsed = chess::read_gap_pgn(reader)?;
            return Ok(Json(json!({"main": parsed.main, "variations": parsed.variations})).into_response());
        }
        let route = chess::preview_pgn(reader)?;
        Ok(Json(route).into_response())
    })
    .await;
    reply.unwrap_or_else(|error| ApiError(error).into_response())
}

struct PreviewInput<'a> {
    bytes: &'a [u8],
    deadline: Instant,
    cancelled: Option<&'a std::sync::atomic::AtomicBool>,
}

impl Read for PreviewInput<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if Instant::now() >= self.deadline
            || self.cancelled.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
        {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.bytes.read(buffer)
    }
}

#[derive(Clone)]
struct PreviewShutdown(tokio::sync::watch::Receiver<bool>);

async fn run_preview<T: Send + 'static>(
    permit: SemaphorePermit<'static>,
    deadline: Instant,
    shutdown: Option<PreviewShutdown>,
    parse: impl FnOnce(&std::sync::atomic::AtomicBool) -> Result<T> + Send + 'static,
) -> Result<T> {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Cancel {
        flag: Arc<AtomicBool>,
        task: tokio::task::AbortHandle,
    }

    impl Drop for Cancel {
        fn drop(&mut self) {
            self.flag.store(true, Ordering::Relaxed);
            self.task.abort();
        }
    }

    let flag = Arc::new(AtomicBool::new(false));
    let worker_flag = flag.clone();
    let worker_shutdown = shutdown.clone();
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let stopped = || {
            worker_flag.load(Ordering::Relaxed)
                || Instant::now() >= deadline
                || worker_shutdown.as_ref().is_some_and(|stop| *stop.0.borrow())
        };
        ensure!(!stopped(), optional_read::Unavailable);
        let result = parse(&worker_flag);
        ensure!(!stopped(), optional_read::Unavailable);
        result
    });
    let _cancel = Cancel { flag, task: task.abort_handle() };
    tokio::select! {
        result = tokio::time::timeout_at(deadline.into(), task) => result
            .map_err(|_| optional_read::Unavailable)?
            .map_err(|_| optional_read::Unavailable)?,
        () = async {
            if let Some(PreviewShutdown(mut stop)) = shutdown
                && stop.wait_for(|stopping| *stopping).await.is_ok()
            {
                return;
            }
            std::future::pending::<()>().await;
        } => Err(optional_read::Unavailable.into()),
    }
}

async fn tactics(State(api): State<application::Tactics>, Query(q): Query<Page>) -> ViewResult {
    api.tactics(q).await
}
#[derive(Clone, Copy)]
struct PgnReceiveDeadline(Instant);

async fn puzzle_import_options(request: Request) -> Response {
    let shutdown = request.extensions().get::<PreviewShutdown>().cloned();
    let deadline = Instant::now() + PGN_DEADLINE;
    let Ok(permit) = TACTIC_IMPORT_PREVIEW.try_acquire() else {
        return ApiError(optional_read::Unavailable.into()).into_response();
    };
    let request = match buffer_pgn_with_limit(request, deadline, TACTIC_PGN_BODY_LIMIT).await {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    let runtime = tokio::runtime::Handle::current();
    let reply = run_preview(permit, deadline, shutdown, move |cancelled| {
        let Json(input) = match runtime.block_on(Json::<tactic_import::PreviewInput>::from_request(
            request,
            &(),
        )) {
            Ok(input) => input,
            Err(error) => return Ok(error.into_response()),
        };
        if input.include_starts {
            return Ok(Json(tactic_import::start_options(&input.source, deadline, cancelled)?).into_response());
        }
        let options = tactic_import::options(
            PreviewInput {
                bytes: input.source.pgn.as_bytes(),
                deadline,
                cancelled: Some(cancelled),
            },
            input.source.puzzle_url.as_deref(),
        )?;
        Ok(Json(options).into_response())
    })
    .await;
    reply.unwrap_or_else(|error| ApiError(error).into_response())
}

async fn save_tactic(
    State(api): State<application::SaveTactic>,
    Extension(PgnReceiveDeadline(deadline)): Extension<PgnReceiveDeadline>,
    Json(input): Json<tactic_import::Input>,
) -> ApiResult {
    api.save_tactic(input, deadline - tactic_import::DELIVERY_TIME)
        .await
}

async fn capture_context(State(api): State<application::CaptureContext>) -> ViewResult {
    api.read().await
}

async fn application_context(
    State(api): State<application::ApplicationContext>,
    activity: Option<axum::Extension<activity::View>>,
) -> impl IntoResponse {
    let context = api.application_context().await;
    if let (Ok(context), Some(axum::Extension(activity))) = (&context, activity) {
        activity.observe_dataset(&context.dataset);
    }
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        context.map(|context| crate::json_view::json_view(context.json)).into_response(),
    )
}

async fn prepare_book_misses(
    State(api): State<application::PrepareBookMisses>,
    Json(input): Json<book_miss::RunCommand>,
) -> ApiResult {
    api.prepare_book_misses(input).await
}

async fn apply_book_misses(
    State(api): State<application::ApplyBookMisses>,
    Json(input): Json<book_miss::RunCommand>,
) -> ApiResult {
    api.apply_book_misses(input).await
}

async fn book_miss_status(
    State(api): State<application::BookMissStatus>,
    Query(input): Query<book_miss::StatusQuery>,
) -> ViewResult {
    api.book_miss_status(input).await
}

async fn book_miss_settings(State(api): State<application::BookMissSettings>) -> ViewResult {
    api.book_miss_settings().await
}

async fn save_book_miss_settings(
    State(api): State<application::SaveBookMissSettings>,
    Json(input): Json<book_miss::SettingsCommand>,
) -> ApiResult {
    api.save_book_miss_settings(input).await
}

async fn preview_opening_miss(
    State(api): State<application::PreviewOpeningMiss>,
    request: Request,
) -> Result<Response, Response> {
    let reader = optional_read::Reader::OpeningMissPreview;
    let (admission, input) = http_analysis::admitted_read_input(request, reader, reader.deadline()).await?;
    Ok(api.preview_opening_miss(admission, input).await.into_response())
}

async fn accept_opening_miss(
    State(api): State<application::AcceptOpeningMiss>,
    Json(command): Json<opening_miss::Command>,
) -> ApiResult {
    api.accept_opening_miss(command).await
}

async fn opening_miss_receipt(
    State(api): State<application::OpeningMissReceipt>,
    UrlPath(request): UrlPath<String>,
    Query(query): Query<opening_miss::DatasetQuery>,
) -> ViewResult {
    api.opening_miss_receipt(request, query).await
}

async fn opening_priority_status(
    State(api): State<application::OpeningPriorityStatus>,
    UrlPath(goal): UrlPath<i64>,
    Query(query): Query<opening_miss::DatasetQuery>,
) -> ViewResult {
    api.opening_priority_status(goal, query).await
}

async fn cancel_opening_priority(
    State(api): State<application::CancelOpeningPriority>,
    UrlPath(goal): UrlPath<i64>,
    Json(query): Json<opening_miss::DatasetQuery>,
) -> ApiResult {
    api.cancel_opening_priority(goal, query).await
}

async fn replace_personal_tactic(
    State(api): State<application::ReplacePersonalTactic>,
    Extension(PgnReceiveDeadline(deadline)): Extension<PgnReceiveDeadline>,
    Json(input): Json<study_card_actions::TacticEdit>,
) -> ApiResult {
    api.replace(input, deadline - tactic_import::DELIVERY_TIME)
        .await
        .map_err(|error| match error.0.downcast::<tactic_import::Rejection>() {
            Ok(rejection) => {
                use tactic_import::Verdict::*;
                let reason = match rejection.verdict {
                    InvalidSolution => "The replacement PGN is invalid.",
                    SetupMismatch => "The replacement must begin with the solver’s move.",
                    Inconclusive => "Tempo could not verify the replacement solution.",
                    Unavailable => "Puzzle verification is temporarily unavailable. Retry the saved change.",
                    Verified => unreachable!("verified is not a rejection"),
                };
                ApiError(tactic_import::Rejection {
                    verdict: rejection.verdict, reason: reason.to_owned(), proposed: None, current: None,
                }.into())
            }
            Err(other) => ApiError(other),
        })
}

async fn save_pgn_capture(
    State(api): State<application::SavePgnCapture>,
    Extension(PgnReceiveDeadline(deadline)): Extension<PgnReceiveDeadline>,
    Json(command): Json<tactic_capture::Command<tactic_import::Input>>,
) -> ViewResult {
    api.save_pgn_capture(command, deadline - tactic_import::DELIVERY_TIME)
        .await
}

async fn capture_receipt(
    State(api): State<application::CaptureReceipt>,
    UrlPath(request): UrlPath<String>,
    Query(query): Query<tactic_capture::ReceiptQuery>,
) -> ViewResult {
    api.capture_receipt(request, query.dataset).await
}

async fn save_lichess_capture(
    State(api): State<application::SaveLichessCapture>,
    Json(command): Json<tactic_capture::Command<tactic_capture::LichessInput>>,
) -> ViewResult {
    api.save_lichess_capture(command).await
}

async fn archives(
    State(api): State<application::Archives>,
    Query(q): Query<games::ArchiveQuery>,
) -> ViewResult {
    api.archives(q).await
}
async fn fork_review(
    State(api): State<application::ForkReview>,
    Query(filter): Query<games::fork_review::Filter>,
) -> ViewResult {
    api.browse(filter).await
}

async fn tactical_trends(
    State(api): State<application::TacticalTrends>,
    Query(query): Query<games::trends::Query>,
) -> ViewResult {
    api.read(query).await
}

async fn tactical_impact(
    State(api): State<application::TacticalImpact>,
    Query(query): Query<games::trends::impact::Query>,
) -> ViewResult {
    api.read(query).await
}

async fn tactical_opportunities(
    State(api): State<application::TacticalOpportunities>,
    Query(query): Query<games::trends::Page>,
) -> ViewResult {
    api.read(query).await
}

async fn missed_tactics(
    State(api): State<application::MissedTactics>,
    Query(query): Query<games::missed_tactics::Query>,
) -> ViewResult {
    api.browse(query).await
}

async fn tactic_scan_status(
    State(api): State<application::TacticScanStatus>,
    Query(query): Query<game_pipeline::TacticStatusQuery>,
) -> ViewResult {
    api.read(query).await
}

async fn better_captures(
    State(api): State<application::BetterCaptures>,
    UrlPath(id): UrlPath<String>,
    Query(query): Query<games::better_captures::Query>,
) -> ViewResult {
    api.read(id, query).await
}

async fn read_game_note(
    State(api): State<application::ReadGameNote>,
    UrlPath((game, ply)): UrlPath<(String, usize)>,
    Query(query): Query<position_notes::Query>,
) -> ViewResult {
    api.read(query.dataset, position_notes::Key { game, ply })
        .await
}

async fn read_tactic_explanation(
    State(api): State<application::ReadTacticExplanation>,
    uri: axum::http::Uri,
    UrlPath((kind, id)): UrlPath<(db::interactive::tactic_explanation::Kind, i64)>,
    Query(address): Query<db::interactive::tactic_explanation::Address>,
) -> ViewResult {
    if uri.path_and_query().is_none_or(|value| value.as_str().len() > 1024)
        || address.dataset.is_empty() || id <= 0 || address.miss_ply >= chess::MAX_PLIES {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    }
    api.read(kind, id, address).await
}

async fn read_tactic_feedback(
    State(api): State<application::ReadTacticFeedback>,
    UrlPath(attempt): UrlPath<i64>,
    Query(query): Query<db::interactive::tactic_feedback::Request>,
) -> ViewResult {
    api.read(query.dataset, attempt).await
}

async fn read_tactic_demonstration(
    State(api): State<application::ReadTacticDemonstration>,
    UrlPath(play): UrlPath<i64>,
    Query(query): Query<db::interactive::tactic_feedback::Request>,
) -> ViewResult {
    api.read(query.dataset, play).await
}

async fn read_move_glyphs(
    State(api): State<application::ReadMoveGlyphs>,
    UrlPath((kind, id)): UrlPath<(db::interactive::move_glyphs::Kind, i64)>,
    Query(address): Query<db::interactive::move_glyphs::Address>,
) -> ViewResult {
    api.read((kind, id, address)).await
}

async fn read_study_note(
    State(api): State<application::ReadStudyNote>,
    UrlPath(attempt): UrlPath<i64>,
    Query(query): Query<position_notes::Query>,
) -> ViewResult {
    api.read(query.dataset, attempt).await
}

async fn read_study_note_address(
    State(api): State<application::ReadStudyNoteAddress>,
    UrlPath(attempt): UrlPath<i64>,
    Query(query): Query<position_notes::Query>,
) -> ViewResult {
    api.read(query.dataset, attempt).await
}

async fn save_game_note(
    State(api): State<application::SaveGameNote>,
    UrlPath((game, ply)): UrlPath<(String, usize)>,
    Json(save): Json<position_notes::Save>,
) -> ViewResult {
    api.save(position_notes::Key { game, ply }, save).await
}

async fn read_game(
    State(api): State<application::ReadGame>,
    UrlPath(id): UrlPath<String>,
    Query(query): Query<games::ReplayQuery>,
) -> ViewResult {
    api.read_game(id, query).await
}
async fn feedback_repertoires(
    State(api): State<application::FeedbackRepertoires>,
    UrlPath(game): UrlPath<String>,
    Query(query): Query<game_feedback::ChoicesQuery>,
) -> ViewResult {
    api.feedback_repertoires(game, query).await
}
async fn game_opening_review(
    State(api): State<application::GameOpeningReview>,
    UrlPath((game, repertoire)): UrlPath<(String, String)>,
    Query(query): Query<game_opening_review::Query>,
) -> ViewResult {
    api.read(game, repertoire, query).await
}
async fn opening_patterns_read(
    State(api): State<application::OpeningPatterns>,
    Query(query): Query<opening_patterns::Query>,
) -> ViewResult {
    api.read(query).await
}

async fn opening_patterns_prepare(
    State(api): State<application::OpeningPatterns>,
    request: Request,
) -> Result<Response, Response> {
    let reader = optional_read::Reader::OpeningPatterns;
    let (admission, input) = http_analysis::admitted_read_input(request, reader, reader.deadline()).await?;
    Ok(api.prepare(admission, input).await.into_response())
}

async fn feedback_view(
    State(api): State<application::FeedbackView>,
    UrlPath((game, repertoire)): UrlPath<(String, String)>,
    Query(query): Query<game_feedback::ReadQuery>,
) -> ViewResult {
    api.feedback_view(game, repertoire, query).await
}
async fn request_feedback(
    State(api): State<application::RequestFeedback>,
    UrlPath((game, repertoire)): UrlPath<(String, String)>,
    Json(input): Json<game_feedback::Request>,
) -> ApiResult {
    api.request_feedback(game, repertoire, input).await
}
async fn job_views(State(api): State<application::JobViews>) -> ViewResult {
    api.job_views().await
}
async fn start_job(
    State(api): State<application::StartJob>,
    Json(input): Json<jobs::StartJob>,
) -> ApiResult {
    api.start_job(input).await
}

async fn upload_games(
    State(api): State<application::UploadGames>,
    Extension(PgnReceiveDeadline(deadline)): Extension<PgnReceiveDeadline>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<mime::Mime>().ok());
    let is_json = content_type.is_some_and(|content_type| {
        content_type.type_() == mime::APPLICATION
            && (content_type.subtype() == mime::JSON || content_type.suffix() == Some(mime::JSON))
    });
    if !is_json {
        return axum::extract::rejection::MissingJsonContentType::default().into_response();
    }
    api.upload_games(body, deadline).await.into_response()
}
async fn retry_job(
    State(api): State<application::RetryJob>,
    UrlPath(id): UrlPath<i64>,
    Json(_): Json<Value>,
) -> ApiResult {
    api.retry_job(id).await
}
async fn settings(State(api): State<application::Settings>) -> ViewResult {
    api.settings().await
}
async fn save_settings(
    State(api): State<application::SaveSettings>,
    Json(names): Json<std::collections::BTreeMap<String, String>>,
) -> ApiResult {
    api.save_settings(names).await
}
async fn new_opening_settings(State(api): State<application::NewOpeningSettings>) -> ViewResult {
    api.new_opening_settings().await
}

async fn learning_settings(State(api): State<application::LearningSettings>) -> ViewResult {
    api.read().await
}
async fn save_learning_settings(
    State(api): State<application::SaveLearningSettings>,
    Json(input): Json<learning_store::Settings>,
) -> ApiResult {
    api.save(input).await
}
async fn game_sync_settings(State(api): State<application::GameSyncSettings>) -> ViewResult {
    api.game_sync_settings().await
}

async fn save_game_sync_settings(
    State(api): State<application::SaveGameSyncSettings>,
    Json(settings): Json<job_store::GameSyncSettings>,
) -> ApiResult {
    api.save_game_sync_settings(settings).await
}

async fn save_new_opening_settings(
    State(api): State<application::SaveNewOpeningSettings>,
    Json(input): Json<queue::UpdateNewOpeningSettings>,
) -> ApiResult {
    api.save_new_opening_settings(input).await
}

async fn coverage_defaults_settings(
    State(api): State<application::CoverageDefaultsSettings>,
) -> ViewResult {
    let mut response = api.read().await?;
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}

async fn save_coverage_defaults_settings(
    State(api): State<application::SaveCoverageDefaultsSettings>,
    Json(settings): Json<coverage_defaults::Change>,
) -> ApiResult {
    api.save(settings).await
}

async fn opening_playback_settings(
    State(api): State<application::OpeningPlaybackSettings>,
) -> ViewResult {
    let mut response = api.read().await?;
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}

async fn save_opening_playback_settings(
    State(api): State<application::SaveOpeningPlaybackSettings>,
    Json(settings): Json<opening_playback::Settings>,
) -> ApiResult {
    api.save(settings).await
}

async fn current(State(api): State<application::Current>) -> impl IntoResponse {
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        api.current().await.into_response(),
    )
}

async fn opening_label(
    State(api): State<application::OpeningLabel>,
    Query(query): Query<opening_line::RunQuery>,
) -> impl IntoResponse {
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        api.read(query).await.into_response(),
    )
}
async fn tactic_title(
    State(api): State<application::TacticTitle>,
    Query(query): Query<db::interactive::study::TacticTitleQuery>,
) -> impl IntoResponse {
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        api.read(query).await.into_response(),
    )
}

async fn opening_handoff(
    State(api): State<application::OpeningHandoff>,
    Query(step): Query<opening_line::StepQuery>,
) -> impl IntoResponse {
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        api.read(step).await.into_response(),
    )
}
async fn save_mistake(
    State(api): State<application::SaveMistake>,
    Json(input): Json<crate::mistake_notes::SaveMistake>,
) -> ApiResult {
    api.apply(input).await
}

async fn study_card_action(
    State(api): State<application::StudyCardAction>,
    Json(input): Json<study_card_actions::Command>,
) -> ApiResult {
    api.apply(input).await
}

async fn marked_cards(
    State(api): State<application::MarkedCards>,
    Query(query): Query<study_card_actions::PageQuery>,
) -> ViewResult {
    api.read(query).await
}

async fn marked_card_detail(
    State(api): State<application::MarkedCardDetail>,
    Query(query): Query<study_card_actions::DetailQuery>,
) -> ViewResult {
    api.read(query).await
}

async fn tactic_for_edit(
    State(api): State<application::TacticForEdit>,
    Query(query): Query<study_card_actions::TacticEditorQuery>,
) -> ViewResult {
    api.read(query).await
}

async fn study_card_analysis(
    State(api): State<application::StudyCardAnalysis>,
    Query(query): Query<study_card_actions::AnalysisQuery>,
) -> impl IntoResponse {
    ([(axum::http::header::CACHE_CONTROL, "no-store")],api.read(query).await.into_response())
}

async fn study_card_notes(
    State(api): State<application::StudyCardNotes>,
    Query(query): Query<study_card_actions::FeedbackQuery>,
) -> ViewResult {
    api.read(query).await
}

async fn game_departure(
    State(api): State<application::GameDeparture>,
    Query(step): Query<opening_line::StepQuery>,
) -> impl IntoResponse {
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        api.read(step).await.into_response(),
    )
}
fn uncached_view(result: ViewResult) -> Response {
    ([(axum::http::header::CACHE_CONTROL, "no-store")], result.into_response()).into_response()
}

async fn opening_correction_count(
    State(api): State<application::OpeningCorrectionCount>,
) -> impl IntoResponse {
    uncached_view(api.read().await)
}

async fn study_counts(State(api): State<application::StudyCounts>) -> impl IntoResponse {
    uncached_view(api.study_counts().await)
}
async fn rebuild_queue(
    State(api): State<application::RebuildQueue>,
    Json(command): Json<daily_store::rebuild::Command>,
) -> ApiResult {
    api.start(command).await
}

async fn queue_rebuild_status(
    State(api): State<application::QueueRebuildStatus>,
    Query(query): Query<daily_store::rebuild::Query>,
) -> impl IntoResponse {
    uncached_view(api.read(query).await)
}

async fn add_study_new(
    State(api): State<application::AddStudyNew>,
    Json(command): Json<daily_store::add_new::Command>,
) -> ApiResult {
    api.add_study_new(command).await
}
#[derive(Deserialize)]
struct StudyDatasetQuery {
    dataset: String,
}

async fn study_add_new_status(
    State(api): State<application::StudyAddNewStatus>,
    UrlPath(request): UrlPath<String>,
    Query(query): Query<StudyDatasetQuery>,
) -> impl IntoResponse {
    uncached_view(api.study_add_new_status(request, query.dataset).await)
}
async fn change_opening_focus(
    State(api): State<application::OpeningStudyFocus>,
    Json(command): Json<daily_store::focus::Command>,
) -> ApiResult {
    api.change(command).await
}

async fn opening_focus_status(
    State(api): State<application::OpeningStudyFocusStatus>,
    Query(query): Query<StudyDatasetQuery>,
) -> ViewResult {
    api.status(query.dataset).await
}

async fn opening_focus_unseen(
    State(api): State<application::OpeningStudyFocusAvailability>,
    Query(query): Query<StudyDatasetQuery>,
) -> ViewResult {
    api.status(query.dataset).await
}

#[derive(Deserialize)]
struct NextScope {
    source: Option<queue_store::TacticSource>,
}

async fn contrast_command(
    State(api): State<application::Contrast>,
    Json(input): Json<Value>,
) -> ApiResult {
    api.apply(input, false).await
}
async fn contrast_practice(
    State(api): State<application::Contrast>,
    Json(input): Json<Value>,
) -> ApiResult {
    api.apply(input, true).await
}

async fn contrast_practice_view(
    State(api): State<application::ContrastPracticeView>,
    request: Request,
) -> impl IntoResponse {
    let reader = optional_read::Reader::ContrastPracticeView;
    let deadline = reader.deadline();
    let response = match optional_read::Admission::new(reader, deadline) {
        Err(error) => ApiError(error).into_response(),
        Ok(admission) => match tokio::time::timeout_at(deadline.into(), Json::from_request(request, &())).await {
            Ok(Ok(Json(input))) => api.read(admission, input).await.into_response(),
            Ok(Err(error)) => error.into_response(),
            Err(_) => ApiError(optional_read::Unavailable.into()).into_response(),
        },
    };
    ([(axum::http::header::CACHE_CONTROL, "no-store")], response)
}

#[derive(Deserialize)]
struct NextBody {
    #[serde(flatten)]
    input: study::Next,
    handoff: Option<daily_store::focus::Handoff>,
}

async fn next_review(
    State(api): State<application::NextReview>,
    Query(scope): Query<NextScope>,
    Json(body): Json<NextBody>,
) -> ApiResult {
    api.next_review((body.input, scope.source, body.handoff)).await
}
async fn answer(
    State(api): State<application::Answer>,
    Json(input): Json<study::AnswerWire>,
) -> ViewResult {
    api.answer(input).await
}
async fn opening_line_command(
    State(api): State<application::OpeningLineCommand>,
    Json(input): Json<opening_line::Command>,
) -> ViewResult {
    api.opening_line(input).await
}
async fn pack_index(State(api): State<application::PackIndex>) -> ViewResult {
    api.pack_index().await
}
async fn pack_theme(
    State(api): State<application::PackTheme>,
    UrlPath(theme): UrlPath<String>,
    Query(page): Query<PackCursor>,
) -> ViewResult {
    api.pack_theme(theme, page).await
}
async fn pack_members(
    State(api): State<application::PackMembers>,
    UrlPath((theme, band)): UrlPath<(String, i64)>,
) -> ViewResult {
    api.pack_members(theme, band).await
}
async fn pack_pending(
    State(api): State<application::PackPending>,
    Query(page): Query<PackCursor>,
) -> ViewResult {
    api.pack_pending(page).await
}
async fn pack_resume(
    State(api): State<application::PackResume>,
    UrlPath(play): UrlPath<i64>,
) -> ViewResult {
    api.pack_resume(play).await
}
async fn pack_start(
    State(api): State<application::PackStart>,
    Json(input): Json<lichess_play::Start>,
) -> ViewResult {
    api.pack_start(input).await
}
async fn random_game_puzzle(
    State(api): State<application::RandomGamePuzzle>,
    Query(input): Query<game_puzzles::random::Draw>,
) -> ViewResult {
    api.read(input).await
}
async fn game_puzzle_collection(
    State(api): State<application::GamePuzzleCollection>,
    Query(input): Query<game_puzzles::Browse>,
) -> ViewResult {
    api.read(input).await
}
async fn game_puzzle_start(
    State(api): State<application::GamePuzzleStart>,
    Json(input): Json<game_puzzles::Start>,
) -> ViewResult {
    api.start(input).await
}
async fn game_puzzle_archive(
    State(api): State<application::GamePuzzleArchive>,
    Query(input): Query<db::interactive::queries::GamePuzzleArchiveQuery>,
) -> ViewResult {
    api.read(input).await
}
async fn game_puzzle_archive_control(
    State(api): State<application::GamePuzzleArchiveControl>,
    Json(input): Json<job_store::PuzzleArchiveControl>,
) -> ApiResult {
    api.control(input).await
}
async fn pack_move(
    State(api): State<application::PackMove>,
    Json(input): Json<full_line::Move>,
) -> ViewResult {
    api.pack_move(input).await
}
async fn study_puzzle_move(
    State(api): State<application::StudyPuzzleMove>,
    Json(input): Json<full_line::Move>,
) -> ViewResult {
    api.study_puzzle_move(input).await
}
async fn answer_correction(State(api): State<application::AnswerCorrection>, Json(input): Json<tactic_correction::Command>) -> ViewResult { api.call(input).await }
async fn study_correction(State(api): State<application::StudyCorrection>, Json(input): Json<tactic_correction::Command>) -> ViewResult { api.call(input).await }
async fn practice_correction(State(api): State<application::PracticeCorrection>, Json(input): Json<tactic_correction::Command>) -> ViewResult { api.call(input).await }
async fn receive_pgn(State(slot): State<Arc<Semaphore>>, request: Request, next: Next) -> Response {
    receive_pgn_with_limit(
        slot,
        request,
        next,
        TACTIC_PGN_BODY_LIMIT,
        tactic_import::DELIVERY_TIME,
    )
    .await
}

async fn receive_authoring_window(
    State(slot): State<Arc<Semaphore>>,
    request: Request,
    next: Next,
) -> Response {
    receive_pgn_with_limit(slot, request, next, PGN_BODY_LIMIT, PGN_DEADLINE).await
}

async fn receive_pgn_with_limit(
    slot: Arc<Semaphore>,
    request: Request,
    next: Next,
    limit: usize,
    duration: Duration,
) -> Response {
    let Ok(_permit) = slot.try_acquire() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "code": "pgn_receive_busy",
                "error": "This PGN intake is busy. Retry the same request."
            })),
        )
            .into_response();
    };
    let deadline = Instant::now() + duration;
    match buffer_pgn_with_limit(request, deadline, limit).await {
        Ok(mut request) => {
            request
                .extensions_mut()
                .insert(PgnReceiveDeadline(deadline));
            next.run(request).await
        }
        Err(error) => error.into_response(),
    }
}

enum PgnBufferError {
    TooLarge,
    Transport,
    Timeout,
}

impl IntoResponse for PgnBufferError {
    fn into_response(self) -> Response {
        match self {
            Self::TooLarge => (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({
                    "code": "pgn_payload_too_large",
                    "error": "The PGN request exceeds the size limit."
                })),
            )
                .into_response(),
            Self::Transport => StatusCode::PAYLOAD_TOO_LARGE.into_response(),
            Self::Timeout => StatusCode::REQUEST_TIMEOUT.into_response(),
        }
    }
}

async fn buffer_pgn_with_limit(
    request: Request,
    deadline: Instant,
    limit: usize,
) -> Result<Request, PgnBufferError> {
    let (parts, body) = request.into_parts();
    if axum::body::HttpBody::size_hint(&body).lower() > limit as u64 {
        return Err(PgnBufferError::TooLarge);
    }
    let bytes =
        match tokio::time::timeout_at(deadline.into(), axum::body::to_bytes(body, limit)).await {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(error))
                if std::error::Error::source(&error)
                    .is_some_and(|source| source.is::<http_body_util::LengthLimitError>()) =>
            {
                return Err(PgnBufferError::TooLarge);
            }
            Ok(Err(_)) => return Err(PgnBufferError::Transport),
            Err(_) => return Err(PgnBufferError::Timeout),
        };
    Ok(Request::from_parts(parts, axum::body::Body::from(bytes)))
}

async fn loopback(State(port): State<u16>, req: Request, next: Next) -> Response {
    let hostname = req.headers().get("host").and_then(|h| h.to_str().ok());
    let host_ok = hostname.is_some_and(|host| {
        host == format!("127.0.0.1:{port}") || host == format!("localhost:{port}")
    });
    let origin_ok = req.headers().get("origin").is_none_or(|origin| {
        origin
            .to_str()
            .ok()
            .is_some_and(|origin| hostname.is_some_and(|host| origin == format!("http://{host}")))
    });
    if !host_ok || !origin_ok {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(req).await
}

fn lock_database(db: &Path) -> Result<std::fs::File> {
    let path = if db.exists() {
        db.canonicalize()?
    } else {
        db.to_owned()
    };
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("worker.lock"))?;
    lock.try_lock_exclusive()
        .context("another service owns this database")?;
    Ok(lock)
}

struct RunningGames {
    ready: tokio::sync::watch::Receiver<bool>,
    thread: std::thread::JoinHandle<Result<()>>,
}

fn start_games(
    db: &Path,
    writer: &writer::Writer,
    staging: &uploads::Staging,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Option<RunningGames> {
    let worker_db = db.to_owned();
    let worker_writer = writer.clone();
    let worker_staging = staging.clone();
    let (mark_ready, ready) = tokio::sync::watch::channel(false);
    match std::thread::Builder::new()
        .name("games-worker".into())
        .spawn(move || {
            // A provider request may outlive the HTTP server's graceful stop.
            // Its writer admission timer must live as long as the Games turn.
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()?;
            let _entered = runtime.enter();
            let result = jobs::worker(
                &worker_db,
                worker_writer,
                worker_staging,
                shutdown,
                mark_ready,
            );
            if let Err(error) = &result {
                eprintln!("Games worker stopped: {error:#}");
            }
            result
        }) {
        Ok(thread) => Some(RunningGames { ready, thread }),
        Err(error) => {
            eprintln!("Could not start Games worker: {error:#}");
            None
        }
    }
}

fn start_game_workers(
    db: &Path,
    writer: &writer::Writer,
    staging: Option<&uploads::Staging>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    #[cfg(test)] configure_recovery_reader: Option<book_miss::ReaderSetup>,
) -> (Option<RunningGames>, Option<std::thread::JoinHandle<()>>) {
    let games = staging.and_then(|staging| start_games(db, writer, staging, shutdown.clone()));
    let recovery = match book_miss::start(
        db.to_owned(),
        writer.clone(),
        shutdown,
        #[cfg(test)]
        configure_recovery_reader,
    ) {
        Ok(worker) => Some(worker),
        Err(error) => {
            eprintln!("Could not start opening miss recovery: {error:#}");
            None
        }
    };
    (games, recovery)
}

fn start_study_preparation(
    plan_db: PathBuf,
    plan_writer: writer::Writer,
    mut plan_shutdown: tokio::sync::watch::Receiver<bool>,
    completion: tokio::sync::watch::Sender<()>,
) -> io::Result<std::thread::JoinHandle<Result<()>>> {
    let plan_runtime = tokio::runtime::Handle::current();
    std::thread::Builder::new()
        .name("tempo-prepare-study".into())
        .spawn(move || -> Result<()> {
            let _completion = completion;
            let _runtime = plan_runtime.enter();
            let shutdown_for_report = plan_shutdown.clone();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                while !*plan_shutdown.borrow() {
                    let retry = Duration::from_secs(2);
                    let stop = plan_shutdown.clone();
                    match plan_runtime.block_on(plan_writer.required_async(
                        Instant::now() + retry,
                        &plan_shutdown,
                        move |db| queue_store::seed_batch_until(db, &stop),
                    )) {
                        Ok(true) => break,
                        Ok(false) => {}
                        Err(error) if *plan_shutdown.borrow() => {
                            return if error.is::<writer::Unavailable>() {
                                Ok(())
                            } else {
                                Err(error).context("Study seed failed while stopping")
                            };
                        }
                        Err(error) => {
                            eprintln!("Study queue preparation failed: {error:#}");
                            plan_runtime.block_on(async {
                                let _ = tokio::time::timeout(retry, plan_shutdown.changed()).await;
                            });
                        }
                    }
                }
                daily_store::run(&plan_db, plan_writer, plan_shutdown)
            }));
            if !*shutdown_for_report.borrow() {
                match &result {
                    Ok(Ok(())) => eprintln!("Study preparation worker returned while serving"),
                    Ok(Err(error)) => eprintln!("Study preparation worker failed while serving: {error:#}"),
                    Err(_) => eprintln!("Study preparation worker panicked while serving"),
                }
            }
            match result {
                Ok(result) => result,
                Err(panic) => std::panic::resume_unwind(panic),
            }
        })
}

async fn serve(db: PathBuf, port: u16, without_worker: bool) -> Result<()> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/dist");
    ensure!(
        path.join("index.html").is_file(),
        "build the UI first with npm --prefix ui ci and npm --prefix ui run build"
    );
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).await?;
    let private = match private_web::listen(&path).await {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("Lean private web unavailable: {error:#}");
            None
        }
    };
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let stop = async {
        tokio::select! { _ = term.recv() => {}, _ = interrupt.recv() => {} }
    };
    serve_on(
        db,
        listener,
        private,
        without_worker,
        stop,
        start_study_preparation,
    )
    .await
}

async fn serve_on(
    db: PathBuf,
    listener: tokio::net::TcpListener,
    private: Option<(tokio::net::TcpListener, private_web::Access)>,
    without_worker: bool,
    stop: impl Future<Output = ()>,
    start_preparation: impl FnOnce(
        PathBuf,
        writer::Writer,
        tokio::sync::watch::Receiver<bool>,
        tokio::sync::watch::Sender<()>,
    ) -> io::Result<std::thread::JoinHandle<Result<()>>>,
) -> Result<()> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/dist");
    let port = listener.local_addr()?.port();
    let db = if db.exists() {
        db.canonicalize()?
    } else {
        let directory = db
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        directory
            .canonicalize()?
            .join(db.file_name().context("enter a database file name")?)
    };
    // Fence the previous worker before any schema or data writes.
    let database_lock = lock_database(&db)?;
    // A writer failure can release its descriptor before the other owners
    // finish. Keep the same lock until the service has drained them all.
    let _shutdown_lock = database_lock.try_clone()?;
    let connection = db::Database::init(&db)?;
    let (dataset, file) = db::registered_identity(&db, &connection)?;
    queue_store::invalidate_saved_order(&connection)?;
    let explorer = file.and_then(|id| explorer_provider::Endpoint::registered(db.clone(), &dataset, id).ok());
    let activity = if cfg!(test) {
        None
    } else {
        activity::Collector::start(&db)
    };
    let (shutdown, _) = tokio::sync::watch::channel(false);
    let (writer, writer_thread) =
        writer::Writer::start_joinable(connection, Some(database_lock), shutdown.subscribe())?;
    let (preparation_complete, preparation_state) = tokio::sync::watch::channel(());
    let preparation = match start_preparation(
        db.clone(),
        writer.clone(),
        shutdown.subscribe(),
        preparation_complete,
    ) {
        Ok(worker) => Some(worker),
        Err(error) => {
            eprintln!("Could not start Study queue preparation: {error}");
            None
        }
    };
    let encounters = tokio::spawn(daily_store::encounters::run(
        db.clone(), writer.clone(), shutdown.subscribe(),
    ));
    let lessons = (!without_worker).then(|| tokio::spawn(
        lesson_analysis::backfill(db.clone(), shutdown.subscribe())));
    let nightly_gaps = tokio::spawn(application::nightly_priority_gaps(
        db.clone(), writer.clone(), shutdown.subscribe(),
    ));
    let forecast = match daily_forecast::start(db.clone(), writer.clone(), shutdown.subscribe()) {
        Ok(thread) => Some(thread),
        Err(error) => {
            eprintln!("Daily forecast unavailable: {error}");
            None
        }
    };
    let (staging, cleaner) = match uploads::Staging::start_joinable(&db, writer.clone(), shutdown.subscribe()) {
        Ok((staging, cleaner)) => (Some(staging), Some(cleaner)),
        Err(error) => {
            eprintln!("Could not start Games staging: {error:#}");
            (None, None)
        }
    };
    let (games, recovery) = if without_worker {
        (None, None)
    } else {
        start_game_workers(
            &db,
            &writer,
            staging.as_ref(),
            shutdown.subscribe(),
            #[cfg(test)]
            None,
        )
    };
    let departure_refresh = if without_worker {
        None
    } else {
        match book_miss::start_refresh(db.clone(), writer.clone(), shutdown.subscribe()) {
            Ok(worker) => Some(worker),
            Err(error) => {
                eprintln!("Could not start opening departure refresh: {error:#}");
                None
            }
        }
    };
    let staging = staging.filter(|_| without_worker || games.is_some());
    let (edit_wake, edit_worker) =
        match opening_reply_job::start(db.clone(), writer.clone(), shutdown.subscribe()) {
            Ok((wake, worker)) => (Some(wake), Some(worker)),
            Err(error) => {
                eprintln!("Could not start opening edit worker: {error:#}");
                (None, None)
            }
        };
    let opening_branches = if without_worker {
        None
    } else {
        match opening_study_branches::start(db.clone(), writer.clone(), shutdown.subscribe()) {
            Ok(worker) => Some(worker),
            Err(error) => {
                eprintln!("Opening branch preparation unavailable: {error}");
                None
            }
        }
    };
    let comparisons = if without_worker { None } else {
        contrast_discovery::start(db.clone(), writer.clone(), contrast_queue::project, contrast_queue::prepare, shutdown.subscribe())
            .map_err(|error| eprintln!("Contrast preparation unavailable: {error}")).ok()
    };
    let (patterns_wake, patterns_worker) =
        match opening_patterns::start(db.clone(), writer.clone(), shutdown.subscribe()) {
            Ok((wake, worker)) => (Some(wake), Some(worker)),
            Err(error) => {
                eprintln!("Opening patterns unavailable: {error}");
                (None, None)
            }
        };
    let impact_worker = (!without_worker).then(|| tokio::spawn(
        tactical_impact_worker::run(db.clone(), writer.clone(), shutdown.subscribe())
    ));
    let review_worker = tokio::spawn(paste_review::run(db.clone(), writer.clone(), shutdown.subscribe()));
    let (runtime, tactic_handoff) = Runtime::new(db, writer.clone(), staging)
        .with_explorer(explorer)
        .with_opening_patterns(patterns_wake)
        .with_opening_reply_worker(edit_wake.clone())
        .with_workers(shutdown.clone());
    let (runtime, games_thread) = match games {
        Some(RunningGames { ready, thread }) => (runtime.with_games_worker(ready), Some(thread)),
        None => (runtime, None),
    };
    let runtime = runtime.with_study_preparation(preparation_state);
    let runtime = Arc::new(runtime);
    let desktop_stop = shutdown.subscribe();
    let private_stop = shutdown.subscribe();
    let desktop_routes = router(&path, port, runtime.clone()).layer(
        middleware::from_fn_with_state(shutdown.subscribe(), bound_shutdown_body),
    );
    let desktop_routes = match &activity {
        Some(activity) => desktop_routes.layer(axum::Extension(activity.view.clone())),
        None => desktop_routes,
    };
    let desktop = axum::serve(listener, desktop_routes)
        .with_graceful_shutdown(wait_for_shutdown(desktop_stop));
    println!("Tempo at http://127.0.0.1:{port}");
    let mut writer_completion = writer.completion();
    let mut writer_exited = false;
    let initiate_shutdown = || {
        if !*shutdown.borrow() {
            shutdown.send_replace(true);
            if let Some(wake) = &edit_wake {
                wake.notify();
            }
        }
    };
    let (served, (), ()) = tokio::join!(
        async {
            let result = desktop.await;
            initiate_shutdown();
            result
        },
        async {
            if let Some((listener, access)) = private {
                let routes = private_router(&path, access, runtime.clone()).layer(middleware::from_fn_with_state(
                    private_stop.clone(), bound_shutdown_body,
                ));
                let routes = match &activity {
                    Some(activity) => routes.layer(axum::Extension(activity.view.clone())),
                    None => routes,
                };
                if let Err(error) = axum::serve(listener, routes)
                    .with_graceful_shutdown(wait_for_shutdown(private_stop)).await
                {
                    eprintln!("Lean private web listener stopped: {error}");
                }
            }
        },
        async {
            tokio::select! {
                () = stop => {},
                () = wait_for_shutdown(shutdown.subscribe()) => {},
                _ = writer_completion.changed() => {
                    writer_exited = true;
                    match *writer_completion.borrow() {
                        Some(writer::WriterExit::Returned) => eprintln!("Tempo writer returned while serving"),
                        Some(writer::WriterExit::Panicked) => eprintln!("Tempo writer panicked while serving"),
                        None => eprintln!("Tempo writer stopped reporting completion while serving"),
                    }
                }
            }
            initiate_shutdown();
        }
    );
    if let Some(worker) = impact_worker {
        if let Err(error) = worker.await { eprintln!("Tactical impact worker stopped: {error}"); }
    }
    if let Err(error) = review_worker.await { eprintln!("Review worker stopped: {error}"); }
    let tactic_stopped = match tactic_handoff {
        Some(handoff) => handoff.join().await,
        None => Ok(()),
    };
    let mut failed = tokio::task::spawn_blocking(move || {
        let mut failed = Vec::new();
        for thread in [
            recovery,
            departure_refresh,
            edit_worker,
            forecast,
            patterns_worker,
            comparisons,
            opening_branches,
        ]
        .into_iter()
        .flatten()
        {
            let name = thread.thread().name().unwrap_or("worker").to_owned();
            if thread.join().is_err() {
                failed.push(format!("{name} panicked"));
            }
        }
        for thread in [preparation, games_thread, cleaner].into_iter().flatten() {
            let name = thread.thread().name().unwrap_or("worker").to_owned();
            match thread.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => failed.push(format!("{name}: {error:#}")),
                Err(_) => failed.push(format!("{name} panicked")),
            }
        }
        failed
    }).await?;
    if let Err(error) = encounters.await {
        eprintln!("Daily encounter worker exited: {error}");
    }
    if let Some(worker) = lessons { let _ = worker.await; }
    if let Err(error) = nightly_gaps.await {
        eprintln!("Nightly Priority Gaps worker exited: {error}");
    }
    match close_writer_after_http_work(&runtime, writer, writer_thread).await {
        Ok(()) if writer_exited => failed.push("tempo-writer exited while serving".into()),
        Ok(()) => {}
        Err(error) => failed.push(format!("{error:#}")),
    }
    ensure!(
        failed.is_empty(),
        "Workers failed during shutdown: {}",
        failed.join(", ")
    );
    tactic_stopped.context("Tactic handoff failed during shutdown")?;
    served?;
    println!("Tempo stopped cleanly");
    Ok(())
}

async fn close_writer_after_http_work(
    runtime: &Runtime,
    writer: writer::Writer,
    writer_thread: std::thread::JoinHandle<Result<()>>,
) -> Result<()> {
    // Both listeners have stopped. Keep the writer and database lock alive
    // until detached blocking work and process reapers release their slots.
    tokio::join!(
        runtime.drain_game_uploads(),
        runtime.drain_content_preparation(),
        optional_read::drain(),
        coverage::drain(),
        gap_edit::drain(),
        opening_maia::drain(),
        explorer_provider::drain_credentials(),
        async {
            let _opening = OPENING_PREVIEW.acquire().await;
            let _tactic = TACTIC_IMPORT_PREVIEW.acquire().await;
        },
    );
    tokio::task::spawn_blocking(move || {
        writer.close();
        match writer_thread.join() {
            Ok(result) => result.context("tempo-writer"),
            Err(_) => anyhow::bail!("tempo-writer panicked"),
        }
    }).await?
}

async fn wait_for_shutdown(mut signal: tokio::sync::watch::Receiver<bool>) {
    let _ = signal.wait_for(|stopping| *stopping).await;
}

// Bound only receipt of incomplete input. An application command which has
// received its body can still settle through its normal writer and receipt.
async fn bound_shutdown_body(
    State(stop): State<tokio::sync::watch::Receiver<bool>>,
    request: Request,
    next: Next,
) -> Response {
    let (mut parts, inner) = request.into_parts();
    parts.extensions.insert(PreviewShutdown(stop.clone()));
    let body = ShutdownBody {
        inner,
        deadline: Box::pin(async move {
            wait_for_shutdown(stop).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        }),
        expired: false,
    };
    next.run(Request::from_parts(parts, axum::body::Body::new(body)))
        .await
}

struct ShutdownBody {
    inner: axum::body::Body,
    deadline: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
    expired: bool,
}

impl http_body::Body for ShutdownBody {
    type Data = axum::body::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        use std::task::Poll;
        if self.expired {
            return Poll::Ready(None);
        }
        if self.deadline.as_mut().poll(cx).is_ready() {
            self.expired = true;
            return Poll::Ready(Some(Err(axum::Error::new(io::Error::new(
                io::ErrorKind::Interrupted,
                "Tempo shut down while receiving the request",
            )))));
        }
        std::pin::Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.expired || self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

fn router(path: &Path, port: u16, app: App) -> Router {
    browser_routes(&app)
        .route("/api/openings/book-backfill", get(book_miss_status))
        .route(
            "/api/openings/book-backfill/prepare",
            post(prepare_book_misses),
        )
        .route("/api/openings/book-backfill/apply", post(apply_book_misses))
        .route("/api/openings/misses/preview", post(preview_opening_miss))
        .route("/api/openings/misses", post(accept_opening_miss))
        .route(
            "/api/openings/misses/receipts/{request}",
            get(opening_miss_receipt),
        )
        .route(
            "/api/openings/introduction-priorities/{goal}",
            get(opening_priority_status),
        )
        .route(
            "/api/openings/introduction-priorities/{goal}/cancel",
            post(cancel_opening_priority),
        )
        .merge(
            Router::new()
                .route("/api/tactics", post(save_tactic))
                .layer(DefaultBodyLimit::max(TACTIC_PGN_BODY_LIMIT))
                .layer(middleware::from_fn_with_state(
                    app.tactics_pgn_receive(),
                    receive_pgn,
                )),
        )
        .route_service("/", ServeFile::new(path.join("index.html")))
        .nest_service("/assets", ServeDir::new(path.join("assets")))
        .layer(middleware::from_fn(observe_browser_request))
        .layer(middleware::from_fn_with_state(port, loopback))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .with_state(app)
}

fn private_router(path: &Path, access: private_web::Access, app: App) -> Router {
    browser_routes(&app)
        .route_service("/", ServeFile::new(path.join("private.html")))
        .nest_service("/assets", ServeDir::new(path.join("assets")))
        .layer(middleware::from_fn(observe_browser_request))
        .layer(middleware::from_fn_with_state(access, private_web::admit))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .with_state(app)
}

async fn observe_browser_request(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    use tempo_activity_wire::{timing, Operation, Outcome};
    let operation = match request.uri().path() {
        "/api/study/next" => Some(Operation::StudyNext),
        "/api/study/contrast" | "/api/study/contrast/practice" | "/api/study/answer" | "/api/study/opening-line" | "/api/study/puzzle-move" => {
            Some(Operation::StudyDecision)
        }
        "/api/study/add-new" => Some(Operation::StudyAddition),
        path if path.starts_with("/api/study/add-new/") => Some(Operation::StudyAdditionReceipt),
        path => match path.strip_prefix("/api/").and_then(|path| path.split('/').next()) {
            None | Some("activity") => None,
            Some("study" | "next" | "answer") => Some(Operation::StudyApi),
            Some("games") => Some(Operation::GamesApi),
            Some("tactics") => Some(Operation::TacticsApi),
            Some("openings") => Some(Operation::OpeningsApi),
            Some("drill") => Some(Operation::DrillApi),
            Some("settings") => Some(Operation::SettingsApi),
            Some(_) => Some(Operation::Http),
        },
    };
    let started = Instant::now();
    let response = next.run(request).await;
    if let Some(operation) = operation {
        let outcome = response.extensions().get::<Outcome>().copied().unwrap_or_else(|| {
            if response.status().is_success() { Outcome::Ok } else { Outcome::Failed }
        });
        timing(operation, outcome, started.elapsed());
    }
    response
}

async fn spar_read(State(op): State<application::SparRead>, axum::extract::Query(query): axum::extract::Query<spar::Browse>) -> ViewResult {
    op.call(query).await
}
async fn spar_command(State(op): State<application::SparCommand>, Json(command): Json<spar::Command>) -> ApiResult {
    op.call(command).await
}
async fn spar_evidence(
    State(op): State<application::SparEvidence>,
    request: Request,
) -> Result<Response, Response> {
    let reader = optional_read::Reader::SparReport;
    let (admission, input) = http_analysis::admitted_read_input(request, reader, reader.deadline()).await?;
    Ok(op.call(admission, input).await.into_response())
}
async fn spar_review_start(
    State(op): State<application::SparReviewStart>,
    request: Request,
) -> Result<Response, Response> {
    let received = tokio::time::Instant::now();
    let reader = optional_read::Reader::SparReport;
    let (admission, input) = http_analysis::admitted_read_input(request, reader, reader.deadline()).await?;
    Ok(op.call(received, admission, input).await.into_response())
}
async fn spar_review_status(State(op): State<application::SparReviewStatus>, Query(input): Query<spar::review::Address>) -> ViewResult {
    op.call(input).await
}
async fn spar_report(
    State(op): State<application::SparReport>,
    request: Request,
) -> Result<Response, Response> {
    let reader = optional_read::Reader::SparReport;
    let (admission, input) = http_analysis::admitted_read_input(request, reader, reader.deadline()).await?;
    Ok(op.call(admission, input).await.into_response())
}
fn browser_routes(app: &App) -> Router<App> {
    // One physical intake window shared by opening authoring endpoints.
    // Games and Tactics keep their independent admission slots.
    let authoring_window = Arc::new(Semaphore::new(1));
    let preparation = app.study_preparation();
    Router::new()
        .route("/api/spar/review", get(spar_review_status).post(spar_review_start).layer(DefaultBodyLimit::max(2048)))
        .route("/api/spar/evidence", post(spar_evidence).layer(DefaultBodyLimit::max(2048)))
        .route("/api/spar/report", post(spar_report).layer(DefaultBodyLimit::max(2048)))
        .route("/api/spar", get(spar_read).post(spar_command).layer(DefaultBodyLimit::max(16 * 1024)))
        .merge(http_drill::routes().with_state(app.drill.clone()))
        .route("/api/openings/repertoires", get(repertoires))
        .route("/api/openings/mistake-notes", get(export_mistake_notes))
        .route("/api/openings/mistake-notes/preview",
            post(preview_mistake_notes).layer(DefaultBodyLimit::max(1024 * 1024)))
        .merge(Router::new()
            .route("/api/openings/mistake-notes", post(import_mistake_notes))
            .layer(DefaultBodyLimit::max(1024 * 1024))
            .layer(middleware::from_fn_with_state(app.note_receive(), receive_note_import)))
        .route(
            "/api/openings/patterns",
            get(opening_patterns_read).post(opening_patterns_prepare),
        )
        .route(
            "/api/health",
            get(move || {
                let unavailable = preparation.as_ref().is_some_and(|signal| signal.has_changed().is_err());
                async move {
                    let mut health = json!({"status":"ready","profile":"lean"});
                    if unavailable {
                        health["study_preparation"] = json!("unavailable");
                    }
                    Json(health)
                }
            }),
        )
        .route("/api/tactics", get(tactics))
        .route("/api/context", get(application_context))
        .route("/api/activity", get(activity::read))
        .route("/api/tactics/capture-context", get(capture_context))
        .route(
            "/api/tactics/capture-receipts/{request}",
            get(capture_receipt),
        )
        .route(
            "/api/tactics/capture/lichess",
            post(save_lichess_capture).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/api/tactics/import-options",
            post(puzzle_import_options).layer(DefaultBodyLimit::max(TACTIC_PGN_BODY_LIMIT)),
        )
        .route(
            "/api/tactics/capture",
            post(save_pgn_capture)
                .layer(DefaultBodyLimit::max(TACTIC_PGN_BODY_LIMIT))
                .layer(middleware::from_fn_with_state(
                    app.tactics_pgn_receive(),
                    receive_pgn,
                )),
        )
        .route(
            "/api/tactics/replace",
            post(replace_personal_tactic)
                .layer(DefaultBodyLimit::max(TACTIC_PGN_BODY_LIMIT))
                .layer(middleware::from_fn_with_state(
                    app.tactics_pgn_receive(),
                    receive_pgn,
                )),
        )
        .route("/api/tactics/packs", get(pack_index))
        .route("/api/tactics/packs/{theme}", get(pack_theme))
        .route("/api/tactics/packs/{theme}/{band}", get(pack_members))
        .route("/api/tactics/game-puzzles/random", get(random_game_puzzle))
        .route("/api/tactics/game-puzzles", get(game_puzzle_collection))
        .route("/api/tactics/game-puzzles/start", post(game_puzzle_start))
        .route("/api/tactics/game-puzzles/archive", get(game_puzzle_archive).post(game_puzzle_archive_control))
        .route("/api/tactics/plays", get(pack_pending).post(pack_start))
        .route("/api/tactics/plays/{play}", get(pack_resume))
        .route("/api/tactics/demonstrations/{play}", get(read_tactic_demonstration))
        .route("/api/tactics/plays/move", post(pack_move))
        .route("/api/study/puzzle-move", post(study_puzzle_move))
        .route("/api/study/answer-correction", post(answer_correction))
        .route("/api/study/puzzle-correction", post(study_correction))
        .route("/api/tactics/plays/correction", post(practice_correction))
        .route("/api/study", get(current))
        .route("/api/tactics/explanations/{kind}/{activity}", get(read_tactic_explanation))
        .route("/api/move-glyphs/{kind}/{id}", get(read_move_glyphs))
        .route(
            "/api/study/tactic-feedback/{attempt}",
            get(read_tactic_feedback),
        )
        .route(
            "/api/study/card-action",
            post(study_card_action).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route("/api/study/marked", get(marked_cards))
        .route(
            "/api/openings/removal-preview",
            get(preview_opening_removal),
        )
        .route("/api/study/marked/card", get(marked_card_detail))
        .route("/api/openings/mistake", get(browse_mistake))
        .route("/api/study/mistake", get(mistake).post(save_mistake).layer(DefaultBodyLimit::max(32 * 1024)))
        .route("/api/study/card-analysis", get(study_card_analysis))
        .route("/api/study/card-notes", get(study_card_notes))
        .route("/api/tactics/edit", get(tactic_for_edit))
        .route("/api/study/opening-handoff", get(opening_handoff))
        .route("/api/study/opening-label", get(opening_label))
        .route("/api/study/tactic-title", get(tactic_title))
        .route("/api/study/game-departure", get(game_departure))
        .route("/api/study/counts", get(study_counts))
        .route("/api/study/opening-corrections", get(opening_correction_count))
        .route(
            "/api/study/add-new",
            post(add_study_new).layer(DefaultBodyLimit::max(1024)),
        )
        .route("/api/study/add-new/{request}", get(study_add_new_status))
        .route(
            "/api/study/opening-focus",
            get(opening_focus_status)
                .post(change_opening_focus)
                .layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/api/study/opening-focus/availability",
            get(opening_focus_unseen),
        )
        .route("/api/study/contrast", post(contrast_command).layer(axum::extract::DefaultBodyLimit::max(1024)))
        .route("/api/study/contrast/practice", post(contrast_practice).layer(axum::extract::DefaultBodyLimit::max(8192)))
        .route("/api/study/contrast/practice/view", post(contrast_practice_view).layer(axum::extract::DefaultBodyLimit::max(8192)))
        .route("/api/study/next", post(next_review))
        .route("/api/study/answer", post(answer))
        .route("/api/study/opening-line", post(opening_line_command))
        .route("/api/coverage", post(http_analysis::start_coverage))
        .route(
            "/api/coverage/variants",
            post(http_analysis::create_variant),
        )
        .route(
            "/api/coverage/variants/{base}/{color}",
            get(http_analysis::list_variants),
        )
        .route(
            "/api/coverage/variants/{variant}",
            get(http_analysis::list_variant_replacements),
        )
        .route(
            "/api/coverage/variants/preview",
            post(http_analysis::preview_variant)
                .layer(DefaultBodyLimit::max(PGN_BODY_LIMIT))
                .layer(middleware::from_fn_with_state(authoring_window.clone(), receive_authoring_window)),
        )
        .route(
            "/api/coverage/variants/compare",
            post(http_analysis::compare_variant)
                .layer(DefaultBodyLimit::max(PGN_BODY_LIMIT))
                .layer(middleware::from_fn_with_state(authoring_window.clone(), receive_authoring_window)),
        )
        .route(
            "/api/coverage/variants/save",
            post(http_analysis::save_variant)
                .layer(DefaultBodyLimit::max(PGN_BODY_LIMIT))
                .layer(middleware::from_fn_with_state(authoring_window.clone(), receive_authoring_window)),
        )
        .route("/api/coverage/{id}/gaps", get(http_analysis::coverage_gaps))
        .route("/api/coverage/{id}/gap", get(http_analysis::inspect_coverage_gap))
        .route("/api/coverage/priority", get(http_analysis::priority_gaps).post(http_analysis::refresh_priority_gaps))
        .route("/api/coverage/priority/gap", get(http_analysis::inspect_priority_gap))
        .route("/api/coverage/exclusions", get(http_analysis::coverage_exclusions).post(http_analysis::change_coverage_exclusion))
        .route(
            "/api/coverage/{id}/studied",
            get(http_analysis::coverage_studied),
        )
        .route(
            "/api/coverage/{id}/apply",
            post(http_analysis::apply_coverage),
        )
        .route(
            "/api/coverage/preview",
            post(http_analysis::preview_gap_edit)
                .layer(DefaultBodyLimit::max(PGN_BODY_LIMIT))
                .layer(middleware::from_fn_with_state(authoring_window.clone(), receive_authoring_window)),
        )
        .route(
            "/api/coverage/correct",
            post(http_analysis::correct_gap)
                .layer(DefaultBodyLimit::max(PGN_BODY_LIMIT))
                .layer(middleware::from_fn_with_state(authoring_window.clone(), receive_authoring_window)),
        )
        .route(
            "/api/coverage/replace",
            post(http_analysis::replace_gap)
                .layer(DefaultBodyLimit::max(PGN_BODY_LIMIT))
                .layer(middleware::from_fn_with_state(authoring_window.clone(), receive_authoring_window)),
        )
        .route(
            "/api/coverage/save",
            post(http_analysis::save_gap)
                .layer(DefaultBodyLimit::max(PGN_BODY_LIMIT))
                .layer(middleware::from_fn_with_state(authoring_window.clone(), receive_authoring_window)),
        )
        .route(
            "/api/coverage/save/{command}",
            get(http_analysis::gap_save_progress),
        )
        .route("/api/openings", post(save_opening)
                .layer(DefaultBodyLimit::max(PGN_BODY_LIMIT))
                .layer(middleware::from_fn_with_state(authoring_window.clone(), receive_authoring_window)))
        .route(
            "/api/openings/maia",
            post(http_analysis::opening_maia).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/api/openings/explorer",
            post(http_analysis::explorer_moves).layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/api/settings/lichess-explorer",
            get(http_analysis::explorer_connection)
                .post(http_analysis::save_explorer_connection)
                .layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/api/openings/browse",
            post(http_analysis::opening_book).layer(DefaultBodyLimit::max(24 * 1024)),
        )
        .route(
            "/api/openings/browse/anchor",
            post(http_analysis::opening_anchor).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/api/openings/browse/conflict",
            post(http_analysis::opening_conflict).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/api/openings/edit",
            get(opening_for_edit)
                .post(edit_opening)
                .layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/api/openings/edit/branch-preview",
            post(preview_opening_branch).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/api/openings/edit/preview",
            post(preview_opening_replacement).layer(DefaultBodyLimit::max(2048)),
        )
        .route("/api/openings/edit/status", get(opening_edit_status))
        .route(
            "/api/openings/consistency/disclosure",
            get(http_analysis::repertoire_review_disclosure),
        )
        .route(
            "/api/openings/consistency/scan",
            post(http_analysis::repertoire_review_scan).layer(DefaultBodyLimit::max(2048)),
        )
        .route(
            "/api/openings/consistency/offers",
            post(http_analysis::repertoire_review_offers).layer(DefaultBodyLimit::max(32 * 1024)),
        )
        .route(
            "/api/openings/consistency/routes",
            post(http_analysis::repertoire_review_routes).layer(DefaultBodyLimit::max(2048)),
        )
        .route(
            "/api/openings/consistency/engine",
            post(http_analysis::repertoire_review_engine).layer(DefaultBodyLimit::max(2048)),
        )
        .route(
            "/api/openings/consistency/reply",
            post(http_analysis::opening_position_reply).layer(DefaultBodyLimit::max(2048)),
        )
        .route(
            "/api/openings/consistency/compare",
            post(http_analysis::repertoire_reply_comparison).layer(DefaultBodyLimit::max(2048)),
        )
        .route(
            "/api/openings/consistency/preview",
            post(http_analysis::repertoire_review_preview).layer(DefaultBodyLimit::max(2048)),
        )
        .route(
            "/api/openings/consistency/save",
            post(http_analysis::repertoire_review_save).layer(DefaultBodyLimit::max(2048)),
        )
        .route(
            "/api/openings/repertoires/{id}/{color}",
            get(repertoire)
                .post(rename_repertoire)
                .layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/api/openings/repertoires/{id}/{color}/lines",
            get(repertoire_lines),
        )
        .route(
            "/api/openings/similar-moves",
            post(http_analysis::browse_similar_moves).layer(DefaultBodyLimit::max(2048)),
        )
        .route(
            "/api/openings/engine-moves",
            post(http_analysis::browse_engine_moves).layer(DefaultBodyLimit::max(2048)),
        )
        .route(
            "/api/analysis/threat",
            post(http_analysis::analyze_threat).layer(DefaultBodyLimit::max(2048)),
        )
        .route(
            "/api/openings/pgn",
            post(preview_opening).layer(DefaultBodyLimit::max(PGN_BODY_LIMIT)),
        )
        .route("/api/games", get(archives))
        .route("/api/games/preview-pgn", post(preview_game).layer(DefaultBodyLimit::max(GAME_PREVIEW_LIMIT)))
        .route("/api/games/preview", post(http_paste::preview).layer(DefaultBodyLimit::max(16384)))
        .route("/api/games/review/status", post(http_paste::status).layer(DefaultBodyLimit::max(2048)))
        .route("/api/games/review/{action}", post(http_paste::command).layer(DefaultBodyLimit::max(524288)))
        .route("/api/games/forks", get(fork_review))
        .route("/api/games/tactical-trends", get(tactical_trends))
        .route("/api/games/tactical-impact", get(tactical_impact))
        .route("/api/games/tactical-opportunities", get(tactical_opportunities))
        .route("/api/games/missed-tactics", get(missed_tactics))
        .route("/api/games/tactic-scan-status", get(tactic_scan_status))
        .route(
            "/api/games/archive/{id}/notes/{ply}",
            get(read_game_note)
                .post(save_game_note)
                .layer(DefaultBodyLimit::max(32 * 1024)),
        )
        .route("/api/study/notes/{attempt}", get(read_study_note))
        .route(
            "/api/study/notes/{attempt}/address",
            get(read_study_note_address),
        )
        .route("/api/games/archive/{id}", get(read_game))
        .route(
            "/api/games/archive/{id}/better-captures",
            get(better_captures),
        )
        .route(
            "/api/games/archive/{id}/repertoires",
            get(feedback_repertoires),
        )
        .route(
            "/api/games/archive/{id}/feedback/{repertoire}",
            get(feedback_view).post(request_feedback),
        )
        .route(
            "/api/games/archive/{id}/opening-review/{repertoire}",
            get(game_opening_review),
        )
        .route("/api/games/jobs", get(job_views).post(start_job))
        .route(
            "/api/games/uploads",
            post(upload_games)
                .layer(DefaultBodyLimit::max(PGN_BODY_LIMIT))
                .layer(middleware::from_fn_with_state(
                    app.games_pgn_receive(),
                    receive_authoring_window,
                )),
        )
        .route("/api/games/jobs/{id}/retry", post(retry_job))
        .route(
            "/api/settings/queue-rebuild",
            get(queue_rebuild_status).post(rebuild_queue).layer(DefaultBodyLimit::max(1024)),
        )
        .route("/api/settings", get(settings).post(save_settings))
        .route(
            "/api/settings/game-sync",
            get(game_sync_settings).post(save_game_sync_settings),
        )
        .route("/api/settings/learning", get(learning_settings).post(save_learning_settings).layer(DefaultBodyLimit::max(1024)))
        .route(
            "/api/settings/new-openings",
            get(new_opening_settings).post(save_new_opening_settings),
        )
        .route(
            "/api/settings/coverage-defaults",
            get(coverage_defaults_settings)
                .post(save_coverage_defaults_settings)
                .layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/api/settings/opening-playback",
            get(opening_playback_settings)
                .post(save_opening_playback_settings)
                .layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/api/settings/book-misses",
            get(book_miss_settings).post(save_book_miss_settings),
        )
}

fn bounded_file(path: &str, limit: usize) -> Result<Vec<u8>> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut input = Vec::new();
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    ensure!(file.metadata()?.is_file(), "Input must be a regular file.");
    file.take(limit as u64 + 1).read_to_end(&mut input)?;
    ensure!(
        input.len() <= limit,
        "Input exceeds the operation size limit."
    );
    Ok(input)
}

fn tactic_engine_endpoint(path: &Path) -> Option<opening_engine::Endpoint> {
    tactic_worker_protocol::private_directory_owner(path)
        .ok()
        .map(|owner| opening_engine::Endpoint::new(path, owner))
}

async fn print_tactic_audit(path: &str, after: &str) -> Result<()> {
    let path = Path::new(path);
    let page = tactic_audit::load(&mut db::Database::read(path)?, after)?;
    let endpoint = tactic_engine_endpoint(path);
    let report = tactic_audit::evaluate(page, endpoint.as_ref()).await;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

async fn import_tactic_file(path: &Path, input: String) -> Result<String> {
    let started = Instant::now();
    let verification_deadline = (started + tactic_import::VERIFICATION_TIME).into();
    let parsed = application::prepare_tactic(verification_deadline, None, move |_, cancelled| {
        let parse = || {
            let bytes = bounded_file(&input, TACTIC_PGN_BODY_LIMIT)?;
            tactic_import::parse_before(serde_json::from_slice(&bytes)?, true, Some(verification_deadline.into_std()), Some(cancelled))
        };
        Ok(parse().map_err(tactic_import::Rejection::invalid)?)
    })
    .await
    .map_err(|error| error.0)?;
    let endpoint = tactic_worker_protocol::private_directory_owner(path)
        .ok()
        .map(|owner| opening_engine::VerificationEndpoint::new(path, owner));
    let decision = parsed
        .check(endpoint.as_ref(), verification_deadline)
        .await?;
    let prepared = application::prepare_tactic(verification_deadline, None, move |stopped, _| {
        Ok(parsed
            .prepared_before(decision, None, &*stopped)
            .map_err(tactic_import::Rejection::invalid)?)
    })
    .await
    .map_err(|error| error.0)?;
    let apply = || -> Result<String> {
        let _lock = lock_database(path)
            .map_err(|error| tactic_import::Rejection::unavailable(error.to_string()))?;
        let mut database = db::Database::open_with_busy_timeout(path, Duration::ZERO)?;
        ensure!(
            db::Database::version(&database)? == db::SCHEMA,
            "Migrate the Tempo database before importing tactics."
        );
        ensure!(
            Instant::now() < started + tactic_import::DELIVERY_TIME,
            tactic_import::Rejection::unavailable("Puzzle import timed out.")
        );
        Ok(tactic_import::apply_authored(&mut database, &prepared)?.id)
    };
    apply().map_err(|error| match error.downcast_ref::<rusqlite::Error>() {
        Some(rusqlite::Error::SqliteFailure(detail, _))
            if matches!(
                detail.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            ) =>
        {
            tactic_import::Rejection::unavailable(
                "The puzzle library is busy. Retry the same draft.",
            )
            .into()
        }
        _ => error,
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    match args.as_slice() {
        [command] if command == "explorer-credential-reader" => explorer_provider::credential_reader(),
        [command, db] if command == "serve" => serve(db.into(), 41823, false).await,
        [command, db, port] if command == "serve" => serve(db.into(), port.parse()?, false).await,
        [command, db, port, flag] if command == "serve" && flag == "--no-worker" => {
            serve(db.into(), port.parse()?, true).await
        }
        [command, directory] if command == "daily-queue-worker" => {
            let directory = PathBuf::from(directory);
            tokio::task::spawn_blocking(move || daily_forecast::worker(&directory)).await?
        }
        [command, directory] if command == "stockfish-cache-usage" => {
            stockfish_cache::describe_usage(Path::new(directory))
        }
        [command, directory, owner, parent] if command == "serve-stockfish-cache" => {
            stockfish_cache::serve(PathBuf::from(directory), owner.parse()?, parent.parse()?).await
        }
        [command, db, backup] if command == "seed-stockfish-cache" => {
            let path = Path::new(db);
            let _lock = lock_database(path)?;
            stockfish_cache::seed(path, Path::new(backup))
        }
        [command, db, backup] if command == "migrate-tactic-storage" => {
            let path = Path::new(db);
            let _lock = lock_database(path)?;
            let source = db::Database::read(path)?;
            if db::Database::version(&source)? < db::TACTIC_STORAGE_SCHEMA {
                job_store::check_material_upgrade(&source)?;
            }
            drop(source);
            db::Database::migrate_tactic_storage(path, Path::new(backup))
        }
        [command, db] if command == "migrate-games" => {
            let path = Path::new(db);
            let _lock = lock_database(path)?;
            db::Database::migrate_empty_or_current(path)
        }
        [command, db, artifact] if command == "import-lichess-packs" => {
            let path = Path::new(db);
            let _lock = lock_database(path)?;
            let mut database = db::Database::init(path)?;
            let report = lichess_catalog::import(&mut database, Path::new(artifact))?;
            println!("{}", serde_json::to_string(&report)?);
            Ok(())
        }
        [command, db] if command == "export-game-tactic-depth-cohort" => {
            let db = db::Database::read(Path::new(db))?;
            println!("{}", tactic_depth_benchmark::cohort(&db)?);
            Ok(())
        }
        [command, db] if command == "audit-game-material" => {
            let db = db::Database::read(Path::new(db))?;
            let snapshot = db.unchecked_transaction()?;
            capture_publication::audit_game_material(&snapshot, |card| {
                println!("{}", serde_json::to_string(card)?);
                Ok(())
            })
        }
        [command, db] if command == "audit-authored-puzzles" => print_tactic_audit(db, "").await,
        [command, db, after] if command == "audit-authored-puzzles" => {
            print_tactic_audit(db, after).await
        }
        [command, db, kind, input] if command == "import-content" && kind == "tactic" => {
            match import_tactic_file(Path::new(db), input.clone()).await {
                Ok(id) => println!("{id}"),
                Err(error) => {
                    if let Some(rejection) = error.downcast_ref::<tactic_import::Rejection>() {
                        println!("{}", serde_json::to_string(rejection)?);
                    }
                    return Err(error);
                }
            }
            Ok(())
        }
        [command, db, kind, input] if command == "import-content" => {
            let _lock = lock_database(Path::new(db))?;
            let mut database = db::Database::init(Path::new(db))?;
            let input = std::io::BufReader::new(std::fs::File::open(input)?);
            let id = match kind.as_str() {
                "opening" => {
                    let request: SaveOpening = serde_json::from_reader(input)?;
                    let identity = request.identity()?;
                    let (plan, variations, _) = request.prepare(&|| false)?;
                    db::interactive::opening_authoring::apply_in_destination(
                        &mut database,
                        &plan,
                        &variations,
                        request.destination.as_ref(),
                        request.source_opening.as_deref(),
                        request.dataset.as_deref(),
                        identity.as_ref(),
                        None,
                    )?
                    .id
                }
                "gap" => {
                    println!(
                        "{}",
                        gap_edit::import(&mut database, serde_json::from_reader(input)?)?
                    );
                    return Ok(());
                }
                _ => anyhow::bail!("choose opening, tactic, or gap"),
            };
            println!("{id}");
            Ok(())
        }
        _ => anyhow::bail!(
            "usage: tempo serve NEW_DB [PORT [--no-worker]] | tempo daily-queue-worker DIRECTORY | tempo migrate-games DB | tempo migrate-tactic-storage DB VERIFIED_BACKUP | tempo import-lichess-packs DB CATALOG | tempo import-content DB opening|tactic|gap INPUT | tempo audit-game-material DB | tempo audit-authored-puzzles DB [AFTER]"
        ),
    }
}

#[cfg(test)]
#[path = "book_miss/worker_tests.rs"]
mod book_recovery_tests;

#[cfg(test)]
mod opening_disclosure_tests;

#[cfg(test)]
mod preview_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn paste_preview_is_independent_of_archive_and_engine() -> Result<()> {
        use axum::body::{Body, to_bytes};
        async fn post_json<S>(mut routes: S, path: &str, body: Value) -> Result<(StatusCode, Value)>
        where
            S: axum::ServiceExt<Request, Response = Response, Error = std::convert::Infallible>,
        {
            let request = Request::builder().uri(path).method("POST")
                .header("host", "127.0.0.1:0").header("content-type", "application/json")
                .body(Body::from(body.to_string()))?;
            let reply = routes.call(request).await?;
            let status = reply.status();
            let bytes = to_bytes(reply.into_body(), 32768).await?;
            Ok((status, serde_json::from_slice(&bytes).unwrap_or_default()))
        }
        let root = tempfile::tempdir()?;
        let database = root.path().join("review.sqlite3");
        let db = Database::init(&database)?;
        let dataset = db::dataset(&db)?;
        let observer = Database::read(&database)?;
        let version = || observer.query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0));
        let writer = writer::Writer::start(db, None)?;
        let routes = router(root.path(), 0, Arc::new(Runtime::new(database, writer, None)));
        let before = version()?;
        let (oversize, _) = post_json(routes.clone(), "/api/games/preview-pgn",
            json!({"pgn":"x".repeat(GAME_PREVIEW_LIMIT)})).await?;
        assert_eq!(oversize, StatusCode::PAYLOAD_TOO_LARGE);
        let (status, game) = post_json(routes.clone(), "/api/games/preview-pgn",
            json!({ "pgn":"[White \"Andy\"]\n\n1. e4 (1. d4) e5 *"})).await?;
        assert_eq!(status, StatusCode::OK, "{game}");
        assert_eq!(game["white"], "Andy");
        assert_eq!(game["route"]["moves"], json!(["e2e4","e7e5"]));
        let mut input = game["route"].clone();
        input["dataset"] = json!(dataset);
        input["color"] = json!("black");
        let dispatches = || (paste_book::DISPATCHES.get(), paste_review::DISPATCHES.get());
        let baseline = dispatches();
        let (status, book) = post_json(routes.clone(), "/api/games/preview", input.clone()).await?;
        assert_eq!(status, StatusCode::OK, "{book}");
        assert_eq!(book["kind"], "gap");
        assert_eq!(book["ply"], 0);
        // A valid start body with an expired command must dispatch once, resolve
        // the absent receipt, and stop before the optional comparison or any write.
        let evaluation = json!({
            "dataset":dataset, "browser":"64de8936-b8b6-42a3-9694-ef2aad29d6b1",
            "review":"24a06c10-f157-43c7-b59d-e8ba95c20f86",
            "command":"46473e4f-c177-4db7-aae9-e93cd2953660", "issued":1,
            "color":"black", "fen":game["route"]["fen"], "moves":game["route"]["moves"],
            "boundary":{"kind":"gap","ply":0,"revision":book["revision"]},"records":[]
        });
        let (status, _) = post_json(routes.clone(), "/api/games/review/start", evaluation.clone()).await?;
        assert_eq!(status, StatusCode::GONE);
        let timely = dispatches();
        assert_eq!(timely, (baseline.0 + 1, baseline.1 + 1));

        async fn delayed<S>(mut routes: S, path: &str, data: String) -> Result<StatusCode>
        where
            S: axum::ServiceExt<Request, Response = Response, Error = std::convert::Infallible>,
        {
            let (tx, rx) = oneshot::channel();
            let body = Body::from_stream(futures_util::stream::once(async {
                Ok::<_, std::io::Error>(rx.await.unwrap())
            }));
            let request = Request::post(path)
                .header("host", "127.0.0.1:0").header("content-type", "application/json")
                .body(body)?;
            let mut pending = Box::pin(routes.call(request));
            assert!(pending.as_mut().poll(&mut std::task::Context::from_waker(std::task::Waker::noop())).is_pending());
            // The complete body is ready, but extraction is not polled again until expiry.
            tx.send(axum::body::Bytes::from(data)).unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            Ok(pending.await?.status())
        }
        let mut observed = Vec::new();
        for bodies in [[input.to_string(), evaluation.to_string()], ["{".into(), "{".into()]] {
            let [preview, evaluate] = bodies;
            let (a,b) = tokio::try_join!(
                delayed(routes.clone(), "/api/games/preview", preview),
                delayed(routes.clone(), "/api/games/review/start", evaluate),
            )?;
            observed.extend([a,b]);
        }
        assert_eq!((observed, dispatches()), (vec![StatusCode::REQUEST_TIMEOUT; 4], timely));
        for path in ["/api/games/preview", "/api/games/review/start"] {
            let (status, _) = post_json(routes.clone(), path, json!({})).await?;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        }
        assert_eq!(dispatches(), timely);
        assert!(!post_json(routes, "/api/games/preview-pgn",
            json!({"pgn":"1. e4 *\n\n1. d4 *"})).await?.0.is_success());
        assert_eq!(version()?, before);
        Ok(())
    }

    #[tokio::test]
    async fn mistake_save_body_budget() -> Result<()> {
        use axum::body::{Body, to_bytes};
        async fn send<S>(mut routes: S, path: &str, body: String) -> Result<Response>
        where
            S: axum::ServiceExt<Request, Response = Response, Error = std::convert::Infallible>,
        {
            let request = Request::builder().uri(path).method("POST")
                .header("host", "127.0.0.1:0").header("content-type", "application/json")
                .body(Body::from(body))?;
            Ok(routes.call(request).await?)
        }

        let root = tempfile::tempdir()?;
        let database = root.path().join("notes.sqlite3");
        let db = Database::init(&database)?;
        let request = "a".repeat(32);
        let payload = json!({
            "request":request,"step":{"dataset":db::dataset(&db)?,"run":1,"revision":2},
            "expected":0,"note":{"text":"\0".repeat(4096),"shapes":vec![["a1","h8"];32]}
        });
        let command: mistake_notes::SaveMistake = serde_json::from_value(payload.clone())?;
        db.execute("INSERT INTO mistake_note_receipts(request,command,revision) VALUES(?1,?2,1)",
            (&request, serde_json::to_string(&command)?))?;
        let writer = writer::Writer::start(db,None)?;
        let routes = router(root.path(),0,Arc::new(Runtime::new(database,writer,None)));
        let body = payload.to_string();
        assert!(body.len() > 16 * 1024 && body.len() < 32 * 1024);
        let path = "/api/study/mistake";
        let response = send(routes.clone(), path, body.clone()).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let receipt: Value = serde_json::from_slice(&to_bytes(response.into_body(),4096).await?)?;
        assert_eq!(receipt, json!({"request":request,"revision":1}));
        let oversized = format!("{body:32769}");
        assert_eq!(send(routes.clone(),path,oversized).await?.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(send(routes,"/api/settings/learning",body).await?.status(), StatusCode::PAYLOAD_TOO_LARGE);
        Ok(())
    }

    #[tokio::test]
    async fn learning_settings_route_fences_stale_dataset_and_revision() -> Result<()> {
        use axum::body::{Body, to_bytes};
        async fn call<S>(mut routes: S, request: Request) -> Result<(StatusCode, Value)>
        where
            S: axum::ServiceExt<Request, Response = Response, Error = std::convert::Infallible>,
        {
            let response = routes.call(request).await?;
            let status = response.status();
            let value = serde_json::from_slice(&to_bytes(response.into_body(),4096).await?)?;
            Ok((status,value))
        }
        let root = tempfile::tempdir()?;
        let database = root.path().join("settings.sqlite3");
        let db = Database::init(&database)?;
        let dataset = db::dataset(&db)?;
        let writer = writer::Writer::start(db,None)?;
        let routes = router(root.path(),0,Arc::new(Runtime::new(database,writer,None)));
        let send = |input: Option<Value>| {
            let routes = routes.clone();
            async move {
                let mut request = Request::builder().uri("/api/settings/learning").header("host","127.0.0.1:0");
                let body = match input {
                    Some(input) => {
                        request = request.method("POST").header("content-type","application/json");
                        Body::from(input.to_string())
                    }
                    None => Body::empty()
                };
                call(routes,request.body(body)?).await
            }
        };
        assert_eq!(send(None).await?, (StatusCode::OK,json!({"dataset":dataset,"revision":0,"retention_percent":97})));
        let command = json!({"dataset":dataset,"revision":0,"retention_percent":99});
        let expected = (StatusCode::OK,json!({"dataset":dataset,"revision":1,"retention_percent":99}));
        assert_eq!(send(Some(command.clone())).await?,expected);
        assert_eq!(send(Some(command)).await?,expected);
        for (input,code) in [
            (json!({"dataset":dataset,"revision":0,"retention_percent":95}),"learning_settings_conflict"),
            (json!({"dataset":"other","revision":1,"retention_percent":99}),"learning_settings_dataset_changed"),
        ] {
            let (status,body) = send(Some(input)).await?;
            assert_eq!(status,StatusCode::CONFLICT);
            assert_eq!(body["code"],code);
        }
        assert_eq!(send(None).await?,expected);
        Ok(())
    }

    #[tokio::test]
    async fn explorer_registration_cannot_mix_a_restored_writer_and_a_sampled_copy() -> Result<()> {
        let _exclusive = explorer_provider::CREDENTIAL_TEST.lock().await;
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let database = root.join("active.sqlite3");
        let copy = root.join("copy.sqlite3");
        let original = Database::init(&database)?;
        original.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        std::fs::copy(&database, &copy)?;
        let dataset = db::dataset(&original)?;
        assert_eq!(db::dataset(&Database::read(&copy)?)?, dataset);

        // Deterministically supply the two observations from an A -> B -> A
        // replacement. The pathname sample sees B while SQLite sees its
        // original, still-current A. Even the copied dataset is identical.
        assert!(
            db::registered_identity(&copy, &original).is_err(),
            "Explorer registered a copied file under the writer's dataset"
        );

        for limit in [0_i64, 65536] {
            original.pragma_update(None, "mmap_size", limit)?;
            let (registered, file) = db::registered_identity(&database, &original)?;
            assert_eq!(registered, dataset);
            assert_eq!(original.pragma_query_value(None, "mmap_size", |row| row.get::<_, i64>(0))?, limit);
            let endpoint = explorer_provider::Endpoint::registered(
                database.clone(), &registered, file.context("Missing writer registration")?,
            )?;
            endpoint.clone().connection(None).await?;
            let backup = root.join("original.sqlite3");
            std::fs::rename(&database, &backup)?;
            std::fs::rename(&copy, &database)?;
            let status = endpoint.clone().connection(None).await;
            std::fs::rename(&database, &copy)?;
            std::fs::rename(&backup, &database)?;
            assert!(status.is_err(), "Copied dataset inherited the registered credential address");
            endpoint.connection(None).await?;
        }
        Ok(())
    }

    #[test]
    fn explorer_setup_requires_the_registered_database_file() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let database = root.join("active.sqlite3");
        let original = Database::init(&database)?;
        // Keep the old connection open for the race without carrying its WAL
        // contents into the later independent check of the replacement.
        original.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        let original_dataset = db::dataset(&original)?;
        assert!(db::registered_identity(&database, &original).is_ok());

        let replacement = root.join("replacement.sqlite3");
        let replaced_dataset = db::dataset(&Database::init(&replacement)?)?;
        assert_ne!(original_dataset, replaced_dataset);
        std::fs::rename(replacement, &database)?;

        // The connection still supplies A's metadata while the filename now
        // addresses B's inode, as in a replacement during service setup.
        assert_eq!(db::dataset(&original)?, original_dataset);
        let rejected = db::registered_identity(&database, &original);
        assert!(
            rejected.is_err(),
            "Explorer setup must reject a split registration"
        );
        assert!(!root.join(".tempo-lichess-explorer").exists());
        drop(original);
        let current = Database::init(&database)?;
        assert_eq!(db::dataset(&current)?, replaced_dataset);
        assert!(db::registered_identity(&database, &current).is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn similar_moves_checks_dataset_before_reading_the_repertoire() -> Result<()> {
        use axum::{
            body::{Body, to_bytes},
            handler::Handler,
        };
        let root = tempfile::tempdir()?;
        let first = Database::init(&root.path().join("first.sqlite3"))?;
        let stale_dataset = db::dataset(&first)?;
        let second_path = root.path().join("second.sqlite3");
        let second = Database::init(&second_path)?;
        let dataset = db::dataset(&second)?;
        assert_ne!(stale_dataset, dataset);
        let _ = catalog::save_opening(
            &second,
            &catalog::OpeningInput {
                name: "Saved line".into(),
                color: "white".into(),
                route: chess::Route {
                    fen: String::new(),
                    moves: vec!["e2e4".into()],
                },
                start_at: 0,
            },
            None,
        )?;
        let repertoire = catalog::repertoires_for_color(&second, "white", "")?
            .pop()
            .context("missing fixture repertoire")?;
        let app = Arc::new(Runtime::new(
            second_path,
            writer::Writer::start(second, None)?,
            None,
        ));
        let fen = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
        let post = |body: Value| {
            let request = Request::post("/api/openings/similar-moves")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            Handler::call(http_analysis::browse_similar_moves, request, app.clone())
        };
        assert_eq!(
            post(json!({"fen":fen,"repertoire_id":repertoire.id,"color":"white"}))
                .await
                .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let stale = post(
            json!({"dataset":stale_dataset,"fen":fen,"repertoire_id":"missing","color":"white"}),
        )
        .await;
        assert_eq!(
            stale.status(),
            StatusCode::OK,
            "Similar must reject a stale dataset before looking up the missing repertoire"
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&to_bytes(stale.into_body(), 1024).await?)?,
            json!({"status":"dataset_changed"})
        );
        let missing =
            post(json!({"dataset":dataset,"fen":fen,"repertoire_id":"missing","color":"white"}))
                .await;
        assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
        let valid = post(
            json!({"dataset":dataset,"fen":fen,"repertoire_id":repertoire.id,"color":"white"}),
        )
        .await;
        assert_eq!(valid.status(), StatusCode::OK);
        let result: Value = serde_json::from_slice(&to_bytes(valid.into_body(), 16 * 1024).await?)?;
        assert_eq!(result["basis"]["dataset"], dataset);
        assert_eq!(result["status"], "ranked");
        assert_eq!(result["moves"][0]["first_move"], "e2e4");
        Ok(())
    }

    #[tokio::test]
    async fn study_preparation_start_failure_leaves_health_and_context_available() -> Result<()> {
        let _admission = db::interactive::study::CURRENT_STUDY_TEST.lock().await;
        let root = tempfile::tempdir()?;
        let database = root.path().join("study.sqlite3");
        let expected_dataset = db::dataset(&Database::init(&database)?)?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let (stop, stopping) = oneshot::channel();
        let server = tokio::spawn(serve_on(
            database,
            listener,
            None,
            true,
            async {
                let _ = stopping.await;
            },
            |_, _, _, _| {
                Err(io::Error::other(
                    "injected Study preparation thread failure",
                ))
            },
        ));
        let result = async {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(8))
                .build()?;
            let health = client
                .get(format!("{origin}/api/health"))
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            assert_eq!(health, json!({"status":"ready","profile":"lean","study_preparation":"unavailable"}));
            let context = client
                .get(format!("{origin}/api/context"))
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            assert_eq!(context, json!({"dataset":expected_dataset}));
            let next = client
                .post(format!("{origin}/api/study/next"))
                .json(&json!({"dataset":expected_dataset}))
                .send()
                .await?;
            assert_eq!(next.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(next.json::<Value>().await?["code"], "study_preparation_unavailable");
            Ok::<_, anyhow::Error>(())
        }
        .await;
        let _ = stop.send(());
        let stopped = tokio::time::timeout(Duration::from_secs(8), server).await??;
        result?;
        stopped
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn settings_rebuild_http_publishes_ranked_slot_and_replays() -> Result<()> {
        let _admission = db::interactive::study::CURRENT_STUDY_TEST.lock().await;
        let root = tempfile::tempdir()?;
        let database = root.path().join("queue-rebuild.sqlite3");
        let mut db = Database::init(&database)?;
        let now = chrono::Utc::now().timestamp();
        let day = daily_store::day_at(now)?;
        let (_, higher) = daily_store::rebuild::fixture(&mut db, now)?;
        let dataset = db::dataset(&db)?;
        let writer = writer::Writer::start(db, None)?;
        let (shutdown, stop) = tokio::sync::watch::channel(false);
        let (completion, ready) = tokio::sync::watch::channel(());
        let worker = start_study_preparation(database.clone(), writer.clone(), stop, completion)?;
        let app = Arc::new(Runtime::new(database.clone(), writer, None).with_study_preparation(ready));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server = tokio::spawn(axum::serve(listener, router(Path::new("."), port, app)).into_future());
        let result = async {
            let client = reqwest::Client::builder().timeout(Duration::from_secs(3)).build()?;
            let origin = format!("http://127.0.0.1:{port}");
            let endpoint = format!("{origin}/api/settings/queue-rebuild");
            let count_url = format!("{origin}/api/study/counts");
            let counts = client.get(&count_url).send().await?.error_for_status()?;
            assert_eq!(counts.headers()["cache-control"], "no-store");
            let before: Value = counts.json().await?;
            assert_eq!(before["new"], 1);
            let stale = client.get(&endpoint)
                .query(&[("request", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"), ("dataset", "wrong")])
                .send().await?;
            assert_eq!(stale.status(), StatusCode::CONFLICT);
            assert_eq!(stale.headers()["cache-control"], "no-store");
            let request = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
            let intent = json!({"dataset":dataset,"day":day,"request":request});
            let status: Value = client.post(&endpoint).json(&intent).send().await?.error_for_status()?.json().await?;
            assert_eq!(status["state"], "preparing");
            let receipt = tokio::time::timeout(Duration::from_secs(6), async {
                loop {
                    let read: Value = client.get(&endpoint).query(&[("dataset", dataset.as_str()), ("request", request)])
                        .send().await?.error_for_status()?.json().await?;
                    if !matches!(read["state"].as_str(), Some("preparing" | "publishing")) {
                        break Ok::<_, anyhow::Error>(read);
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }).await??;
            assert_eq!(receipt["state"], "rebuilt");
            let after: Value = client.get(&count_url).send().await?.error_for_status()?.json().await?;
            for key in ["new", "reviews", "captured", "games", "immediate"] {
                assert_eq!(before[key], after[key], "{key}");
            }
            let replay: Value = client.post(&endpoint).json(&intent).send().await?.error_for_status()?.json().await?;
            assert_eq!(replay, receipt);
            client.post(format!("{origin}/api/study/next")).json(&json!({"dataset":dataset}))
                .send().await?.error_for_status()?;
            let read = Database::read(&database)?;
            let issued: String = read.query_row("SELECT card_id FROM queue_issued", [], |row| row.get(0))?;
            assert_eq!(issued, higher);
            Ok::<_, anyhow::Error>(())
        }.await;
        server.abort();
        let _ = server.await;
        shutdown.send(true)?;
        tokio::task::spawn_blocking(move || worker.join().expect("Study worker panicked")).await??;
        result
    }

    #[tokio::test]
    async fn study_next_serves_personal_tactics_when_opening_witness_is_unavailable() -> Result<()> {
        let _admission = db::interactive::study::CURRENT_STUDY_TEST.lock().await;
        let root = tempfile::tempdir()?;
        let database = root.path().join("study.sqlite3");
        let mut db = Database::init(&database)?;
        let dataset = db::dataset(&db)?;
        let now = chrono::Utc::now().timestamp();
        let day = daily_store::day_at(now)?;
        let fen = chess::fen(&chess::position("")?);
        let opening = catalog::prepare_opening(&catalog::OpeningInput {
            name: "Opening with unavailable route".into(),
            color: "white".into(),
            start_at: 0,
            route: chess::Route { fen: fen.clone(), moves: vec!["d2d4".into()] },
        })?;
        catalog::apply_opening(&db, &opening, None, false)?;
        games::test_puzzle_game(&db, "fixture-game", Some(&day))?;
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured,source_game_id,source_ply)
             VALUES('regular','tactic','Regular','white',?1,'regular','[\"e2e4\"]',0,NULL,NULL),
                   ('captured','tactic','Captured','white',?1,'captured','[\"e2e4\"]',1,NULL,NULL),
                   ('game','tactic','Game','white',?1,'game','[\"e2e4\"]',0,'fixture-game',0)",
            [&fen],
        )?;
        db.execute("INSERT INTO learning VALUES('regular',1,1,?1,?1)", [now - 86_400])?;
        catalog::publish_game_puzzle_day(&db, "game", Some(day.parse()?))?;
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, now)?;
        let line: String = db.query_row("SELECT id FROM active_opening_routes", [], |row| row.get(0))?;
        opening_catalog::set_test_canonical_route(&db, &line, None)?;
        queue_store::invalidate_saved_order(&db)?;
        daily_store::order::prepare_test(&mut db, now)?;

        let writer = writer::Writer::start(db, None)?;
        let app = Arc::new(Runtime::new(database.clone(), writer.clone(), None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server = tokio::spawn(axum::serve(listener, router(Path::new("."), port, app)).into_future());
        let result = async {
            let client = reqwest::Client::builder().timeout(Duration::from_secs(3)).build()?;
            let base = format!("http://127.0.0.1:{port}/api/study");
            let mut after = Value::Null;
            for expected in ["regular", "captured", "game"] {
                let reply = client.post(format!("{base}/next"))
                    .json(&json!({"after":after,"dataset":dataset})).send().await?;
                let status = reply.status();
                let view: Value = reply.json().await?;
                assert_eq!(status, StatusCode::OK, "expected {expected}: {view}");
                let attempt = view["attempt"].as_i64().context("missing issued attempt")?;
                let read = Database::read(&database)?;
                assert_eq!(study_store::test_attempt_card(&read, attempt)?, expected);
                let intent = json!({"attempt":attempt,"dataset":dataset,"played":"e2e4"});
                let answer: Value = client.post(format!("{base}/answer"))
                    .json(&intent).send().await?.error_for_status()?.json().await?;
                assert_eq!(answer["rating"], "Good");
                after = json!(attempt);
                if expected == "captured" {
                    // The first capture answer commits a waiting confirmation and
                    // dirties the order. This routed fixture has no background
                    // preparation thread, so exercise the owner preparation turn.
                    let preparing = client.post(format!("{base}/next"))
                        .json(&json!({"after":after,"dataset":dataset})).send().await?;
                    assert_eq!(preparing.status(), StatusCode::SERVICE_UNAVAILABLE);
                    assert_eq!(preparing.json::<Value>().await?["code"], "study_preparing");
                    writer.foreground(move |db| {
                        assert!(crate::capture_recall::waiting(db, "captured")?);
                        assert!(crate::db::prior_review(db, "captured")?.is_none());
                        daily_store::order::prepare_test(db, now)
                    }).await?;
                }
            }
            Ok::<_, anyhow::Error>(())
        }.await;
        server.abort();
        let _ = server.await;
        result
    }

    #[tokio::test]
    async fn startup_refresh_preserves_active_study_and_answer_replay() -> Result<()> {
        let _admission = db::interactive::study::CURRENT_STUDY_TEST.lock().await;
        let root = tempfile::tempdir()?;
        let database = root.path().join("study.sqlite3");
        let mut db = Database::init(&database)?;
        let dataset = db::dataset(&db)?;
        let now = chrono::Utc::now().timestamp();
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES('retained','tactic','Retained','white',?1,'retained','[\"e2e4\"]')",
            [chess::fen(&chess::position("")?)],
        )?;
        db.execute("INSERT INTO learning VALUES('retained',1,1,?1,?1)", [now - 60])?;
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, now)?;
        let retained = review::next_at(&mut db, study::Next { after: None, dataset: None }, now)?
            .expect("retained attempt");
        let attempt = retained.attempt;
        let retained = serde_json::to_value(retained)?;
        drop(db);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let (stop, stopping) = oneshot::channel();
        let server = tokio::spawn(serve_on(
            database.clone(), listener, None, true,
            async { let _ = stopping.await; },
            |_, _, _, _| Err(io::Error::other("injected preparation launch failure")),
        ));
        let result = async {
            let client = reqwest::Client::builder().timeout(Duration::from_secs(8)).build()?;
            let current = client.get(format!("{origin}/api/study")).send().await?
                .error_for_status()?.json::<Value>().await?;
            assert_eq!(current, retained, "refresh does not replace the active exercise");
            let read = Database::read(&database)?;
            assert!(read.query_row(
                "SELECT basis IS NULL FROM study_order_state WHERE singleton=1", [],
                |row| row.get::<_, bool>(0),
            )?, "old order must be invalid before serving");
            drop(read);
            let answer = json!({"dataset":dataset,"attempt":attempt,"played":"e2e4"});
            let first = client.post(format!("{origin}/api/study/answer")).json(&answer).send().await?
                .error_for_status()?.json::<Value>().await?;
            let replay = client.post(format!("{origin}/api/study/answer")).json(&answer).send().await?
                .error_for_status()?.json::<Value>().await?;
            assert_eq!(replay, first, "answer replay is independent of order preparation");
            let read = Database::read(&database)?;
            assert_eq!(read.query_row("SELECT count(*) FROM attempts WHERE result IS NOT NULL", [], |row| row.get::<_, i64>(0))?, 1);
            Ok::<_, anyhow::Error>(())
        }.await;
        let _ = stop.send(());
        let stopped = tokio::time::timeout(Duration::from_secs(8), server).await??;
        result?;
        stopped
    }

    #[tokio::test]
    async fn study_preparation_exit_is_reported_while_other_endpoints_stay_available() -> Result<()> {
        let _admission = db::interactive::study::CURRENT_STUDY_TEST.lock().await;
        let root = tempfile::tempdir()?;
        let database = root.path().join("study.sqlite3");
        let dataset = db::dataset(&Database::init(&database)?)?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let (stop, stopping) = oneshot::channel();
        let (exit, exiting) = std::sync::mpsc::channel();
        let server = tokio::spawn(serve_on(database, listener, None, true, async {
            let _ = stopping.await;
        }, |_, _, _, completion| {
            std::thread::Builder::new().spawn(move || {
                let _completion = completion;
                let _ = exiting.recv();
                Ok(())
            })
        }));
        let result = async {
            let client = reqwest::Client::new();
            let health = async || -> Result<Value> {
                Ok(client.get(format!("{origin}/api/health")).send().await?.json().await?)
            };
            assert_eq!(health().await?, json!({"status":"ready","profile":"lean"}));
            exit.send(())?;
            tokio::time::timeout(Duration::from_secs(3), async {
                while health().await?["study_preparation"] != "unavailable" {
                    tokio::task::yield_now().await;
                }
                Ok::<_, anyhow::Error>(())
            }).await??;
            let context: Value = client.get(format!("{origin}/api/context")).send().await?.json().await?;
            assert_eq!(context["dataset"], dataset);
            let next = client.post(format!("{origin}/api/study/next"))
                .json(&json!({"dataset":dataset}))
                .send().await?;
            assert_eq!(next.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(next.json::<Value>().await?["code"], "study_preparation_unavailable");
            Ok::<_, anyhow::Error>(())
        }.await;
        let _ = exit.send(());
        let _ = stop.send(());
        let stopped = tokio::time::timeout(Duration::from_secs(8), server).await??;
        result?;
        stopped
    }

    #[tokio::test]
    async fn study_addition_worker_loss_preserves_receipts_and_fences_waiting_admission() -> Result<()> {
        async fn send<S>(mut router: S, mut request: Request) -> Result<(StatusCode, Value)>
        where
            S: axum::ServiceExt<Request, Response = Response, Error = std::convert::Infallible>,
        {
            request.headers_mut().insert("host", "127.0.0.1:0".parse()?);
            let response = router.call(request).await?;
            let status = response.status();
            let value = serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 4096).await?)?;
            Ok((status, value))
        }

        let root = tempfile::tempdir()?;
        let database = root.path().join("study.sqlite3");
        let db = Database::init(&database)?;
        let dataset = db::dataset(&db)?;
        let now = chrono::Utc::now().timestamp();
        let day = daily_store::day_at(now)?;
        let settled = "abcd0000000000000000000000000001";
        let pending = "abcd0000000000000000000000000002";
        let rejected = "abcd0000000000000000000000000003";
        db.execute(
            "INSERT INTO study_add_new(request,day,kind,quantity,expires,outcome,added)
             VALUES(?1,?2,'tactic',1,?3,'added',1)",
            (settled, &day, now + 60),
        )?;
        let writer = writer::Writer::start(db, None)?;
        let (worker, preparation) = tokio::sync::watch::channel(());
        let app = Arc::new(Runtime::new(database, writer.clone(), None).with_study_preparation(preparation));
        let routes = router(root.path(), 0, app);
        let add = |request| {
            Ok::<_, anyhow::Error>(axum::http::Request::builder()
                .method("POST")
                .uri("/api/study/add-new")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(json!({
                    "dataset":dataset, "day":day, "request":request, "kind":"tactic", "quantity":1
                }).to_string()))?)
        };
        let status = |request| {
            Ok::<_, anyhow::Error>(axum::http::Request::builder()
                .uri(format!("/api/study/add-new/{request}?dataset={dataset}"))
                .body(axum::body::Body::empty())?)
        };
        assert_eq!(
            send(routes.clone(), add(pending)?).await?,
            (StatusCode::OK, json!({"status":"pending"})),
        );

        let (claimed, writing) = oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let blocker = writer.submit(false, move |_| {
            let _ = claimed.send(());
            held.recv_timeout(Duration::from_secs(3))?;
            Ok(())
        })?;
        writing.await?;
        let waiting = tokio::spawn(send(routes.clone(), add(rejected)?));
        tokio::time::timeout(Duration::from_secs(1), async {
            while writer.queued_foreground() == 0 {
                tokio::task::yield_now().await;
            }
        }).await?;
        drop(worker);
        release.send(())?;
        blocker.wait().await?;

        for (code, response) in [
            waiting.await??,
            send(routes.clone(), status(pending)?).await?,
            send(routes.clone(), add(pending)?).await?,
        ] {
            assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(response["code"], "study_preparation_unavailable");
        }
        for request in [status(settled)?, add(settled)?] {
            assert_eq!(
                send(routes.clone(), request).await?,
                (StatusCode::OK, json!({"status":"added","added":1})),
            );
        }
        assert_eq!(
            send(routes, status(rejected)?).await?,
            (StatusCode::OK, json!({"status":"missing"})),
        );
        assert_eq!(
            writer.foreground(move |db| Ok(db.query_row(
                "SELECT COUNT(*) FROM study_add_new WHERE outcome IS NULL AND request=?1",
                [pending], |row| row.get::<_, u32>(0),
            )?)).await?,
            1,
            "worker loss must leave the addressed pending request intact",
        );
        Ok(())
    }

    #[tokio::test]
    async fn writer_exit_stops_serving_with_a_failure_without_an_operator_signal() -> Result<()> {
        let root = tempfile::tempdir()?;
        let database = root.path().join("study.sqlite3");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let (ready, writer) = oneshot::channel();
        let server = tokio::spawn(serve_on(
            database,
            listener,
            None,
            true,
            std::future::pending(),
            |db, writer, stop, completion| {
                let _ = ready.send(writer.clone());
                start_study_preparation(db, writer, stop, completion)
            },
        ));
        let writer = tokio::time::timeout(Duration::from_secs(5), writer).await??;
        let response = reqwest::Client::builder().timeout(Duration::from_secs(5)).build()?
            .get(format!("{origin}/api/health")).send().await?;
        assert_eq!(response.status(), StatusCode::OK);
        writer.close();
        let error = tokio::time::timeout(Duration::from_secs(8), server).await??
            .expect_err("writer exit was reported as a clean stop");
        assert!(format!("{error:#}").contains("tempo-writer exited while serving"));
        Ok(())
    }

    #[tokio::test]
    async fn writer_panic_signals_its_cause_before_managed_failure() -> Result<()> {
        let root = tempfile::tempdir()?;
        let database = root.path().join("study.sqlite3");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let (ready, writer) = oneshot::channel();
        let server = tokio::spawn(serve_on(
            database,
            listener,
            None,
            true,
            std::future::pending(),
            |db, writer, stop, completion| {
                let _ = ready.send(writer.clone());
                start_study_preparation(db, writer, stop, completion)
            },
        ));
        let writer = tokio::time::timeout(Duration::from_secs(5), writer).await??;
        let mut completion = writer.completion();
        let admission = writer.submit(false, |_db| -> Result<()> {
            panic!("injected physical writer failure");
        })?;
        tokio::time::timeout(Duration::from_secs(5), completion.changed()).await??;
        assert_eq!(*completion.borrow(), Some(writer::WriterExit::Panicked));
        assert!(admission.wait().await.is_err());
        let error = tokio::time::timeout(Duration::from_secs(8), server)
            .await??
            .expect_err("writer panic was reported as a clean stop");
        assert!(format!("{error:#}").contains("tempo-writer panicked"));
        Ok(())
    }

    #[tokio::test]
    async fn repertoire_page_rejects_another_dataset_without_returning_choices() -> Result<()> {
        let root = tempfile::tempdir()?;
        let database = root.path().join("repertoire-page.sqlite3");
        let db = Database::init(&database)?;
        let dataset = db::dataset(&db)?;
        let repertoire = catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Saved repertoire".into(),
                color: "white".into(),
                route: chess::parse_gap_pgn("1. e4 *")?.main,
                start_at: 0,
            },
            None,
        )?;
        drop(db);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let (stop, stopping) = oneshot::channel();
        let server = tokio::spawn(serve_on(
            database,
            listener,
            None,
            true,
            async {
                let _ = stopping.await;
            },
            start_study_preparation,
        ));
        let result = async {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(8))
                .build()?;
            let endpoint = format!("{origin}/api/openings/repertoires?learner_color=white");
            let unscoped = client
                .get(&endpoint)
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            assert_eq!(unscoped[0]["id"], repertoire);
            let addressed = client
                .get(&endpoint)
                .query(&[("dataset", &dataset)])
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            assert_eq!(addressed, unscoped);
            let stale = client
                .get(&endpoint)
                .query(&[("dataset", "previous-dataset")])
                .send()
                .await?;
            assert_eq!(stale.status(), StatusCode::CONFLICT);
            let payload = stale.json::<Value>().await?;
            assert_eq!(payload["code"], "stale_dataset");
            assert!(!payload.to_string().contains(&repertoire));
            let other_dataset = if dataset == "a".repeat(32) { "b" } else { "a" }.repeat(32);
            let stale_report = client
                .get(format!("{origin}/api/openings/patterns"))
                .query(&[
                    ("dataset", other_dataset.as_str()),
                    ("repertoire", repertoire.as_str()),
                    ("color", "white"),
                    ("days", "30"),
                ])
                .send()
                .await?;
            assert_eq!(stale_report.status(), StatusCode::CONFLICT);
            assert_eq!(stale_report.json::<Value>().await?, payload);
            Ok::<_, anyhow::Error>(())
        }
        .await;
        let _ = stop.send(());
        let stopped = tokio::time::timeout(Duration::from_secs(8), server).await??;
        result?;
        stopped
    }

    #[tokio::test]
    async fn opening_focus_continuation_fences_peer_selection() -> Result<()> {
        check_focus_continuation(true).await?;
        check_focus_continuation(false).await
    }

    async fn check_focus_continuation(issue_focused: bool) -> Result<()> {
        let root = tempfile::tempdir()?;
        let now = chrono::Utc::now().timestamp();
        let day = daily_store::day_at(now)?;
        let path = root.path().join("handoff.sqlite3");
        let mut db = Database::init(&path)?;
        db.execute("UPDATE new_opening_settings SET opening_limit=1", [])?;
        let dataset = db::dataset(&db)?;
        let repertoire = catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Opening".into(), color: "white".into(),
            route: chess::parse_gap_pgn("1. e4 *")?.main, start_at: 0,
        }, None)?;
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, now)?;
        let writer = writer::Writer::start(db, None)?;
        let app = Arc::new(Runtime::new(path, writer.clone(), None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server =
            tokio::spawn(axum::serve(listener, router(root.path(), port, app)).into_future());
        let result = async {
            let client = reqwest::Client::builder().timeout(Duration::from_secs(3)).build()?;
            let origin = format!("http://127.0.0.1:{port}");
            let post = |path: &str, body: Value| client.post(format!("{origin}/api/study/{path}"))
                .header("Origin", &origin).json(&body).send();
            let next = |request: &str, destination: &str, day: &str, dataset: &str| post("next", json!({
                "after":null, "dataset":dataset,
                "handoff":{"destination":destination,"request":request,"day":day}
            }));
            let changes = || writer.foreground(|db| Ok(db.total_changes()));
            let original = "f1000000000000000000000000000020";
            let peer = "f1000000000000000000000000000021";
            for (request, expected) in [(original, 0), (peer, 3)] {
                let receipt = post("opening-focus", json!({
                    "action":"start", "dataset":dataset, "request":request, "expected":expected,
                    "day":day, "repertoire":repertoire, "color":"white"
                })).await?.error_for_status()?.json::<Value>().await?;
                assert_eq!(receipt["active"], true);
                for active in [true, false] {
                    if !active {
                        post("opening-focus", json!({
                            "action":"stop","dataset":dataset,"request":request
                        })).await?.error_for_status()?;
                    }
                    writer.foreground(move |db| daily_store::prepare_test_day(db, now)).await?;
                    let before = changes().await?;
                    let destination = if active { "repertoire" } else { "daily" };
                    let wrong = if active { "daily" } else { "repertoire" };
                    for (id, target, observed) in [(request, wrong, day.as_str()),
                        (request, destination, "2000-01-01"), (original, "daily", &day),
                        (original, "repertoire", &day)] {
                        if id == request && target == destination && observed == day { continue; }
                        let response = next(id, target, observed, &dataset).await?;
                        assert_eq!(response.status(), StatusCode::CONFLICT, "{id} {target}");
                        assert_eq!(response.json::<Value>().await?["code"], "focus_changed");
                    }
                    let stale = next(request, destination, &day, "previous").await?;
                    assert_eq!(stale.json::<Value>().await?["code"], "stale_dataset");
                    assert_eq!(changes().await?, before);
                    if request == peer && active == issue_focused {
                        let issued = next(request, destination, &day, &dataset).await?
                            .error_for_status()?.json::<Value>().await?;
                        assert!(!issued.is_null());
                        let after = changes().await?;
                        let resumed = next(request, destination, &day, &dataset).await?
                            .error_for_status()?.json::<Value>().await?;
                        assert_eq!(resumed["attempt"], issued["attempt"]);
                        assert_eq!(changes().await?, after);
                    }
                }
            }
            Ok::<_, anyhow::Error>(())
        }.await;
        server.abort();
        writer.close();
        result
    }

    #[tokio::test]
    async fn opening_focus_reads_require_the_observed_dataset() -> Result<()> {
        let root = tempfile::tempdir()?;
        let now = chrono::Utc::now().timestamp();
        let day = daily_store::day_at(now)?;
        let seed =
            |name: &str| -> Result<(std::path::PathBuf, rusqlite::Connection, String, String)> {
                let path = root.path().join(name);
                let mut db = Database::init(&path)?;
                let dataset = db::dataset(&db)?;
                let repertoire = catalog::save_opening(
                    &db,
                    &catalog::OpeningInput {
                        name: "Shared opening".into(),
                        color: "white".into(),
                        route: chess::parse_gap_pgn("1. e4 *")?.main,
                        start_at: 0,
                    },
                    None,
                )?;
                while !queue_store::seed_batch(&mut db)? {}
                daily_store::prepare_test_day(&mut db, now)?;
                Ok((path, db, dataset, repertoire))
            };
        let (_, mut previous, previous_dataset, previous_repertoire) = seed("previous.sqlite3")?;
        let (path, current, dataset, repertoire) = seed("current.sqlite3")?;
        assert_ne!(previous_dataset, dataset);
        assert_eq!(previous_repertoire, repertoire);
        let request = "f1000000000000000000000000000020";
        let start = |dataset: &str| {
            json!({
                "action":"start","dataset":dataset,"request":request,"day":day,"expected":0,
                "repertoire":repertoire,"line":repertoire,"color":"white"
            })
        };
        previous.execute(
            "INSERT INTO learning SELECT id,3,5,?1,?2 FROM active_cards",
            (now - 3600, now + 3600),
        )?;
        daily_store::focus::apply(
            &mut previous,
            serde_json::from_value(start(&previous_dataset))?,
            now,
        )?;
        let previous_status = serde_json::to_value(daily_store::focus::status(&previous, now)?)?;
        assert_eq!(
            serde_json::to_value(daily_store::focus::unseen(&previous, now)?)?,
            json!({"request":request,"unseen":false}),
        );
        let writer = writer::Writer::start(current, None)?;
        let app = Arc::new(Runtime::new(path, writer.clone(), None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server =
            tokio::spawn(axum::serve(listener, router(root.path(), port, app)).into_future());
        let result = async {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(3))
                .build()?;
            let origin = format!("http://127.0.0.1:{port}");
            let status = format!("{origin}/api/study/opening-focus");
            let availability = format!("{status}/availability");
            let get =
                |endpoint: &str, dataset: &str| client.get(endpoint).query(&[("dataset", dataset)]);
            let inactive: Value = get(&status, &dataset)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            assert_eq!(inactive, json!({"day":day,"revision":0,"focus":null}));
            let wrong = get(&status, &previous_dataset).send().await?;
            assert_eq!(wrong.status(), StatusCode::CONFLICT);
            assert_eq!(wrong.json::<Value>().await?["code"], "stale_dataset");
            assert_eq!(
                client.get(&status).send().await?.status(),
                StatusCode::BAD_REQUEST
            );
            assert_eq!(
                client.get(&availability).send().await?.status(),
                StatusCode::BAD_REQUEST
            );

            let accepted: Value = client
                .post(&status)
                .header("Origin", &origin)
                .json(&start(&dataset))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            assert_eq!(accepted, json!({"request":request,"active":true}));
            let active: Value = get(&status, &dataset)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            assert_eq!(
                active["focus"]["request"],
                previous_status["focus"]["request"]
            );
            assert_eq!(active["revision"], previous_status["revision"]);
            let scoped: Value = get(&availability, &dataset)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            assert_eq!(scoped, json!({"request":request,"unseen":true}));
            let wrong = get(&availability, &previous_dataset).send().await?;
            assert_eq!(wrong.status(), StatusCode::CONFLICT);
            assert_eq!(wrong.json::<Value>().await?["code"], "stale_dataset");

            let poisoned = repertoire.clone();
            writer
                .foreground(move |db| {
                    db.execute(
                        "UPDATE openings SET canonical_route='{}' WHERE id=?1",
                        [poisoned],
                    )?;
                    Ok(())
                })
                .await?;
            assert!(
                !get(&availability, &dataset)
                    .send()
                    .await?
                    .status()
                    .is_success()
            );
            let after: Value = get(&status, &dataset)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            assert_eq!(after, active);
            Ok::<_, anyhow::Error>(())
        }
        .await;
        server.abort();
        writer.close();
        result
    }

    #[tokio::test]
    async fn study_addition_receipts_stay_with_the_original_dataset() -> Result<()> {
        let root = tempfile::tempdir()?;
        let now = chrono::Utc::now().timestamp();
        let yesterday = now - 86_400;
        let mut previous = Database::init(&root.path().join("previous.sqlite3"))?;
        let previous_dataset = db::dataset(&previous)?;
        let repertoire = catalog::save_opening(
            &previous,
            &catalog::OpeningInput {
                name: "Previous repertoire".into(),
                color: "white".into(),
                route: chess::parse_gap_pgn("1. e4 *")?.main,
                start_at: 0,
            },
            None,
        )?;
        while !queue_store::seed_batch(&mut previous)? {}
        daily_store::prepare_test_day(&mut previous, yesterday)?;

        let request = "f1000000000000000000000000000010";
        let focus = "f1000000000000000000000000000011";
        let old_day = daily_store::day_at(yesterday)?;
        daily_store::focus::apply(
            &mut previous,
            serde_json::from_value(json!({
                "action":"start", "dataset":previous_dataset, "request":focus, "day":old_day,
                "expected":0, "repertoire":repertoire, "line":repertoire, "color":"white"
            }))?,
            yesterday,
        )?;
        let saved = json!({
            "dataset":previous_dataset, "day":old_day, "request":request,
            "kind":"opening", "quantity":1, "opening_focus":focus
        });
        let settled = serde_json::to_value(daily_store::add_new::submit(
            &mut previous,
            serde_json::from_value(saved.clone())?,
            yesterday,
        )?)?;
        assert_eq!(settled, json!({"status":"added","added":0}));

        let database = root.path().join("active.sqlite3");
        let active = Database::init(&database)?;
        let active_dataset = db::dataset(&active)?;
        assert_ne!(previous_dataset, active_dataset);
        let writer = writer::Writer::start(active, None)?;
        let app = Arc::new(Runtime::new(database, writer.clone(), None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server =
            tokio::spawn(axum::serve(listener, router(root.path(), port, app)).into_future());
        let result = async {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(3))
                .build()?;
            let origin = format!("http://127.0.0.1:{port}");
            let submit = format!("{origin}/api/study/add-new");
            let receipt = format!("{submit}/{request}");
            let post = |input: &Value| client.post(&submit).header("Origin", &origin).json(input);
            let get = |dataset: &str| client.get(&receipt).query(&[("dataset", dataset)]);
            let active_command = json!({
                "dataset":active_dataset, "day":daily_store::day_at(now)?,
                "request":request, "kind":"tactic", "quantity":1
            });
            let pending: Value = post(&active_command)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            assert_eq!(pending, json!({"status":"pending"}));

            for response in [
                post(&saved).send().await?,
                get(&previous_dataset).send().await?,
            ] {
                assert_eq!(response.status(), StatusCode::CONFLICT);
                assert_eq!(response.json::<Value>().await?["code"], "stale_dataset");
            }
            let unfenced = client.get(&receipt).send().await?;
            assert_eq!(unfenced.status(), StatusCode::BAD_REQUEST);

            let response = get(&active_dataset).send().await?.error_for_status()?;
            assert_eq!(response.headers()["cache-control"], "no-store");
            assert_eq!(response.json::<Value>().await?, pending);
            let mut collision = active_command.clone();
            collision["quantity"] = json!(2);
            assert_eq!(
                post(&collision)
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<Value>()
                    .await?,
                json!({"status":"conflict"}),
            );
            assert_eq!(
                get(&active_dataset)
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<Value>()
                    .await?,
                pending,
            );
            Ok::<_, anyhow::Error>(())
        }
        .await;
        server.abort();
        writer.close();
        result?;

        let before_replay = previous.total_changes();
        assert_eq!(
            serde_json::to_value(daily_store::add_new::status(
                &previous,
                request,
                &previous_dataset,
            )?)?,
            settled
        );
        assert_eq!(
            serde_json::to_value(daily_store::add_new::submit(
                &mut previous,
                serde_json::from_value(saved)?,
                now,
            )?)?,
            settled
        );
        assert_eq!(previous.total_changes(), before_replay);
        Ok(())
    }

    #[tokio::test]
    async fn library_repertoire_reads_reject_a_stale_dataset() -> Result<()> {
        let root = tempfile::tempdir()?;
        let stale_dataset = db::dataset(&Database::init(&root.path().join("previous.sqlite3"))?)?;
        let database = root.path().join("active.sqlite3");
        let db = Database::init(&database)?;
        let dataset = db::dataset(&db)?;
        assert_ne!(dataset, stale_dataset);
        let repertoire = catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Active repertoire".into(),
                color: "white".into(),
                route: chess::parse_gap_pgn("1. e4 *")?.main,
                start_at: 0,
            },
            None,
        )?;
        let writer = writer::Writer::start(db, None)?;
        let app = Arc::new(Runtime::new(database, writer, None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server =
            tokio::spawn(axum::serve(listener, router(root.path(), port, app)).into_future());
        let result = async {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(3))
                .build()?;
            let endpoint =
                format!("http://127.0.0.1:{port}/api/openings/repertoires/{repertoire}/white");
            let lines = format!("{endpoint}/lines");
            let mut observed = Vec::new();
            for response in [
                client
                    .get(&endpoint)
                    .query(&[("dataset", &stale_dataset)])
                    .send()
                    .await?,
                client
                    .get(&lines)
                    .query(&[("dataset", &stale_dataset)])
                    .send()
                    .await?,
                client
                    .get(&lines)
                    .query(&[("dataset", &stale_dataset), ("after", &repertoire)])
                    .send()
                    .await?,
            ] {
                let status = response.status();
                let payload: Value = response.json().await?;
                observed.push((status, payload["code"].clone()));
            }
            assert_eq!(
                observed,
                vec![(StatusCode::CONFLICT, json!("stale_dataset")); 3],
                "stale Library reads must stop before loading a name or checking a lines cursor"
            );

            let gaps: Value = client
                .get(&endpoint)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            let name: Value = client
                .get(&endpoint)
                .query(&[("dataset", &dataset)])
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            assert_eq!(name["id"], repertoire);
            assert_eq!(gaps, name);
            assert_eq!(
                client.get(&lines).send().await?.status(),
                StatusCode::BAD_REQUEST
            );
            let page: Value = client
                .get(&lines)
                .query(&[("dataset", &dataset)])
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            assert_eq!(page.as_array().unwrap().len(), 1);
            assert_eq!(page[0]["id"], repertoire);
            assert_eq!(page[0]["dataset"], dataset);
            let tail: Value = client
                .get(&lines)
                .query(&[("dataset", &dataset), ("after", &repertoire)])
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            assert_eq!(tail, json!([]));
            Ok::<_, anyhow::Error>(())
        }
        .await;
        server.abort();
        result
    }

    #[tokio::test]
    async fn browser_opening_save_rejects_invalid_input_and_recovers_accepted_receipts()
    -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("opening-save.sqlite3");
        let db = Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        let repertoire = catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Saved repertoire".into(),
                color: "white".into(),
                route: chess::parse_gap_pgn("1. e4 *")?.main,
                start_at: 0,
            },
            None,
        )?;
        let writer = writer::Writer::start(db, None)?;
        let app = Arc::new(Runtime::new(path.clone(), writer.clone(), None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server =
            tokio::spawn(axum::serve(listener, router(root.path(), port, app)).into_future());
        let result = async {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(3))
                .build()?;
            let url = format!("http://127.0.0.1:{port}/api/openings");
            let post = |body: &Value| client.post(&url).json(body).send();
            let payload = |request: &str, name: &str, color: &str, moves: &[&str], target: &str| {
                json!({"dataset":dataset,"request":request,"name":name,"color":color,
                    "route":{"fen":"","moves":moves},"start_at":0,
                    "destination":{"kind":"existing","repertoire_id":target}})
            };
            let wrong_side = payload(
                "88077437-550b-4477-a0db-fb2019850cd1",
                "Wrong side",
                "black",
                &["e2e4"],
                &repertoire,
            );
            let blank_name = payload(
                "88077437-550b-4477-a0db-fb2019850cd2",
                " \t",
                "white",
                &["e2e4"],
                &repertoire,
            );
            let missing = payload(
                "88077437-550b-4477-a0db-fb2019850cd3",
                "New continuation",
                "white",
                &["e2e4", "e7e5", "g1f3"],
                "missing",
            );
            let reader = Database::read(&path)?;
            let counts = || {
                reader.query_row(
                    "SELECT (SELECT count(*) FROM openings), (SELECT count(*) FROM cards),
                        (SELECT count(*) FROM gap_save_receipt)",
                    [],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, i64>(2)?,
                        ))
                    },
                )
            };
            let baseline = counts()?;
            let mut rejections = Vec::new();
            for input in [&wrong_side, &blank_name, &missing] {
                let response = post(input).await?;
                let status = response.status();
                let failure: Value = response.json().await?;
                assert!(
                    !failure["error"]
                        .as_str()
                        .unwrap_or_default()
                        .trim()
                        .is_empty()
                );
                rejections.push((status, failure["code"].clone()));
            }
            assert_eq!(
                (rejections, counts()?),
                (
                    vec![(StatusCode::BAD_REQUEST, json!("invalid_opening_save")); 3],
                    baseline
                ),
                "definitive opening Save rejections must be typed and leave no effects"
            );

            let mut corrected = missing;
            corrected["destination"]["repertoire_id"] = json!(repertoire);
            writer
                .submit(false, |db| {
                    db.execute_batch(
                        "CREATE TRIGGER fail_browser_receipt BEFORE INSERT ON gap_save_receipt
                     BEGIN SELECT RAISE(ABORT, 'injected browser receipt failure'); END;",
                    )?;
                    Ok(())
                })?
                .wait()
                .await?;
            let storage = post(&corrected).await?;
            assert_eq!(storage.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert!(storage.json::<Value>().await?.get("code").is_none());
            assert_eq!(counts()?, baseline);
            writer
                .submit(false, |db| {
                    db.execute_batch("DROP TRIGGER fail_browser_receipt")?;
                    Ok(())
                })?
                .wait()
                .await?;

            let _lookup = optional_read::Reader::OpeningBrowserSaveReceipt
                .slot()
                .try_acquire()?;
            let uncertain = post(&wrong_side).await?;
            assert_eq!(uncertain.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(uncertain.json::<Value>().await?["code"], "view_unavailable");
            assert_eq!(counts()?, baseline);
            let accepted: Value = post(&corrected).await?.error_for_status()?.json().await?;
            assert_eq!(accepted["repertoire"]["id"], repertoire);
            let effects = counts()?;
            assert_eq!(effects.0, baseline.0 + 1);
            assert_eq!(effects.1, baseline.1 + 1);
            assert_eq!(effects.2, baseline.2 + 1);
            writer
                .submit(false, move |db| {
                    assert_eq!(db.execute(
                    "DELETE FROM repertoire_choices WHERE repertoire_id=?1 AND color='white'",
                    [repertoire],
                )?, 1);
                    Ok(())
                })?
                .wait()
                .await?;
            let replayed: Value = post(&corrected).await?.error_for_status()?.json().await?;
            assert_eq!(replayed, accepted);
            assert_eq!(counts()?, effects);
            Ok::<_, anyhow::Error>(())
        }
        .await;
        server.abort();
        result
    }

    // These HTTP tests share the process-wide preview permit.
    static TACTIC_PREVIEW_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn direct_opening_edit_tags_current_http_receipt_and_preserves_legacy_replay()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("direct-opening-edit.sqlite3");
        let db = Database::init(&database)?;
        let line = catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Starting line".into(),
                color: "white".into(),
                route: chess::Route {
                    fen: String::new(),
                    moves: vec!["e2e4".into(), "e7e5".into(), "g1f3".into()],
                },
                start_at: 0,
            },
            None,
        )?;
        let dataset = db::dataset(&db)?;
        let revision = opening_replacement::revision(&db, &line)?;
        let new_moves = json!(["e2e4", "e7e6", "g1f3"]);
        let command = |family: &str, moves: &Value| {
            chess::id(&[
                family,
                &dataset,
                &line,
                &revision.to_string(),
                &moves.to_string(),
            ])
        };
        let historical = [
            (
                json!(["d2d4"]),
                json!({"id":"retained-line","revision":revision,"requeued":2}),
            ),
            (
                json!(["g1f3"]),
                json!({"id":"early-line","revision":revision}),
            ),
        ];
        for (moves, receipt) in &historical {
            opening_replacement::record_receipt(
                &db,
                &command("saved-line-edit-v1", moves),
                receipt,
            )?;
        }
        let app = Arc::new(Runtime::new(
            database.clone(),
            writer::Writer::start(db, None)?,
            None,
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server =
            tokio::spawn(axum::serve(listener, router(directory.path(), port, app)).into_future());
        let result = async {
            let client = reqwest::Client::builder().timeout(Duration::from_secs(3)).build()?;
            let url = format!("http://127.0.0.1:{port}/api/openings/edit");
            let post = |body: &Value| client.post(&url).json(body).send();
            let edit = json!({"kind":"edit_route","dataset":dataset,"line_id":line,"revision":revision,"moves":new_moves});
            let first: Value = post(&edit).await?.error_for_status()?.json().await?;
            assert_eq!(first["kind"], "route_edited");
            assert_eq!(first["repertoire"], json!({"id":line,"color":"white"}));
            let fixture = db::Database::open(&database)?;
            fixture.execute("UPDATE openings SET canonical_route=NULL WHERE id=?1", [&line])?;
            drop(fixture);
            assert_eq!(post(&edit).await?.error_for_status()?.json::<Value>().await?, first);
            for (moves, receipt) in &historical {
                let old = json!({"dataset":dataset,"line_id":line,"revision":revision,"moves":moves});
                assert_eq!(post(&old).await?.error_for_status()?.text().await?, receipt.to_string());
            }

            let saved = Database::read(&database)?;
            assert_eq!(opening_replacement::receipt(&saved, &command("saved-line-route-edit-v2", &new_moves))?, Some(json!({
                "id":first["id"],"revision":first["revision"],"requeued":0,
            })));
            assert_eq!(saved.query_row("SELECT count(*) FROM gap_save_receipt", [], |row| row.get::<_, usize>(0))?, 3);
            Ok(())
        }.await;
        server.abort();
        result
    }

    #[tokio::test]
    async fn browse_trim_removes_selected_suffix_and_keeps_other_lines() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("browse-trim.sqlite3");
        let db = Database::init(&database)?;
        let moves = ["e2e4", "e7e5", "g1f3", "b8c6", "f1c4", "g8f6", "d2d3"];
        let sibling_moves = ["e2e4", "e7e5", "g1f3", "b8c6", "f1c4", "f8c5", "c2c3"];
        let save = |name: &str, tape: &[&str], repertoire: Option<&str>| {
            catalog::save_opening(&db, &catalog::OpeningInput {
                name: name.into(), color: "white".into(), start_at: 0,
                route: chess::Route { fen: String::new(), moves: tape.iter().map(|m| m.to_string()).collect() },
            }, repertoire)
        };
        let line = save("Two Knights", &moves, None)?;
        let sibling = save("Giuoco Piano", &sibling_moves, Some(&line))?;
        let other = save("Sicilian", &["e2e4", "c7c5", "g1f3"], None)?;
        let shared: String = db.query_row("SELECT id FROM cards WHERE repertoire_id=?1 AND answers=json_array('f1c4')", [&line], |r| r.get(0))?;
        let retired: String = db.query_row("SELECT id FROM cards WHERE repertoire_id=?1 AND answers=json_array('d2d3')", [&line], |r| r.get(0))?;
        for card in [&shared, &retired] {
            db.execute("INSERT INTO learning VALUES(?1,4.5,3.2,100,900000)", [card])?;
        }
        let learning = |db: &Connection, card: &str| -> Result<(f64, f64, i64, i64)> {
            Ok(db.query_row("SELECT stability,difficulty,last_at,due_at FROM learning WHERE card_id=?1", [card],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?)
        };
        let retained = [learning(&db, &shared)?, learning(&db, &retired)?];
        let dataset = db::dataset(&db)?;
        let app = Arc::new(Runtime::new(database.clone(), writer::Writer::start(db, None)?, None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server = tokio::spawn(axum::serve(listener, router(directory.path(), port, app)).into_future());
        let result = async {
            let client = reqwest::Client::builder().timeout(Duration::from_secs(5)).build()?;
            let url = format!("http://127.0.0.1:{port}/api/openings");
            let book = json!({"dataset":dataset,"moves":[],"book":{"id":line,"color":"white"}});
            let page: Value = client.post(format!("{url}/browse")).json(&book).send().await?.error_for_status()?.json().await?;
            let revision = page["books"][0]["revision"].as_i64().expect("Browse edit revision");
            assert_eq!(page["books"][0]["next"], json!(["e2e4"]));
            let command = json!({"kind":"trim_route","dataset":dataset,"line_id":line,"revision":revision,"moves":&moves[..5]});
            let edit = |body: &Value| client.post(format!("{url}/edit")).json(body).send();
            let mut invalid = command.clone();
            invalid["moves"] = json!(["d2d4"]);
            assert_eq!(edit(&invalid).await?.status(), StatusCode::BAD_REQUEST);
            let receipt: Value = edit(&command).await?.error_for_status()?.json().await?;
            assert_eq!(receipt["kind"], "route_trimmed");
            assert_eq!(receipt["archived"], false);
            let read = Database::read(&database)?;
            let count = |db: &Connection| -> Result<i64> { Ok(db.query_row("SELECT count(*) FROM gap_save_receipt", [], |r| r.get(0))?) };
            let accepted_count = count(&read)?;
            assert_eq!(edit(&command).await?.error_for_status()?.json::<Value>().await?, receipt);
            assert_eq!(count(&read)?, accepted_count);
            assert_eq!(opening_replacement::revision(&read, &line)?, receipt["revision"].as_i64().unwrap());
            assert!(read.query_row("SELECT opening_retired=0 FROM cards WHERE id=?1", [&shared], |r| r.get::<_, bool>(0))?);
            assert!(read.query_row("SELECT opening_retired=1 FROM cards WHERE id=?1", [&retired], |r| r.get::<_, bool>(0))?);
            assert_eq!([learning(&read, &shared)?, learning(&read, &retired)?], retained);
            let mut stale = command.clone();
            stale["moves"] = json!([]);
            assert_eq!(edit(&stale).await?.status(), StatusCode::CONFLICT);
            let page: Value = client.post(format!("{url}/browse")).json(&book).send().await?.error_for_status()?.json().await?;
            for (id, expected) in [(&receipt["id"], json!(&moves[..5])), (&json!(sibling), json!(sibling_moves))] {
                let route: String = read.query_row("SELECT route FROM authored_openings WHERE id=?1",
                    [id.as_str().unwrap()], |row| row.get(0))?;
                assert_eq!(serde_json::from_str::<Value>(&route)?["moves"], expected);
            }
            let mut fork = book.clone();
            fork["moves"] = json!(&moves[..5]);
            let fork: Value = client.post(format!("{url}/browse")).json(&fork).send().await?.error_for_status()?.json().await?;
            assert_eq!(fork["books"][0]["next"], json!(["f8c5"]));
            let archive = json!({"kind":"trim_route","dataset":dataset,"line_id":receipt["id"],"revision":page["books"][0]["revision"],"moves":[]});
            let archived: Value = edit(&archive).await?.error_for_status()?.json().await?;
            assert_eq!(archived["archived"], true);
            assert_eq!(edit(&archive).await?.error_for_status()?.json::<Value>().await?, archived);
            let db = Database::read(&database)?;
            let active: Vec<String> = db.prepare("SELECT id FROM authored_openings ORDER BY id")?.query_map([], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
            let mut expected = vec![sibling, other];
            expected.sort();
            assert_eq!(active, expected);
            assert!(db.query_row("SELECT opening_retired=0 FROM cards WHERE id=?1", [&shared], |r| r.get::<_, bool>(0))?);
            assert!(db.query_row("SELECT opening_retired=1 FROM cards WHERE id=?1", [&retired], |r| r.get::<_, bool>(0))?);
            assert_eq!([learning(&db, &shared)?, learning(&db, &retired)?], retained);
            assert_eq!(db.query_row("SELECT archived FROM saved_opening_versions WHERE id=?1", [&line], |r| r.get::<_, bool>(0))?, true);
            Ok(())
        }.await;
        server.abort();
        result
    }

    #[tokio::test]
    async fn browse_trim_unavailable_prefix_is_conclusive_without_effects() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("unavailable-trim.sqlite3");
        let db = Database::init(&database)?;
        let save = |name: &str, moves: &[&str], repertoire: Option<&str>| {
            catalog::save_opening(&db, &catalog::OpeningInput {
                name: name.into(), color: "white".into(), start_at: 0,
                route: chess::Route { fen: String::new(), moves: moves.iter().map(|m| m.to_string()).collect() },
            }, repertoire)
        };
        let prefix = save("Prefix", &["e2e4", "e7e5"], None)?;
        let line = save("Longer", &["e2e4", "e7e5", "g1f3"], Some(&prefix))?;
        opening_catalog::archive_line(&db, &prefix)?;
        db.execute("UPDATE openings SET canonical_route=NULL WHERE id=?1", [&prefix])?;
        let dataset = db::dataset(&db)?;
        let revision = opening_replacement::revision(&db, &prefix)?;
        let app = Arc::new(Runtime::new(database.clone(), writer::Writer::start(db, None)?, None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server = tokio::spawn(axum::serve(listener, router(directory.path(), port, app)).into_future());
        let result = async {
            let client = reqwest::Client::builder().timeout(Duration::from_secs(5)).build()?;
            let url = format!("http://127.0.0.1:{port}/api/openings/edit");
            let command = json!({"kind":"trim_route","dataset":dataset,"line_id":line,"revision":revision,"moves":["e2e4", "e7e5"]});
            let response = client.post(&url).json(&command).send().await?;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(response.json::<Value>().await?["code"], "invalid_opening_edit");
            let db = Database::read(&database)?;
            assert_eq!(opening_replacement::revision(&db, &prefix)?, revision);
            assert_eq!(db.query_row("SELECT count(*) FROM gap_save_receipt", [], |r| r.get::<_, i64>(0))?, 0);
            assert!(db.query_row("SELECT EXISTS(SELECT 1 FROM authored_openings WHERE id=?1)", [&line], |r| r.get::<_, bool>(0))?);
            let archive = json!({"kind":"trim_route","dataset":dataset,"line_id":line,"revision":revision,"moves":[]});
            let receipt = client.post(&url).json(&archive).send().await?.error_for_status()?.json::<Value>().await?;
            assert_eq!(receipt["archived"], true);
            assert_eq!(client.post(&url).json(&archive).send().await?.error_for_status()?.json::<Value>().await?, receipt);
            Ok(())
        }.await;
        server.abort();
        result
    }

    #[tokio::test]
    async fn ordinary_multi_branch_save_requires_exact_identity_and_replays() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("opening-branch-save.sqlite3");
        let mut db = Database::init(&database)?;
        while !queue_store::seed_batch(&mut db)? {}
        let dataset = db::dataset(&db)?;
        let writer = writer::Writer::start(db, None)?;
        let app = Arc::new(Runtime::new(database.clone(), writer.clone(), None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server = tokio::spawn(axum::serve(listener, router(directory.path(), port, app)).into_future());
        let result = async {
            let client = reqwest::Client::builder().timeout(Duration::from_secs(5)).build()?;
            let url = format!("http://127.0.0.1:{port}/api/openings");
            let mut command = json!({"name":"Branch fixture","color":"white","dataset":dataset,
                "route":{"fen":chess::fen(&chess::position("")?),"moves":["e2e4","c7c5","g1f3"]},"start_at":0,
                "variations":[{"fen":chess::fen(&chess::position("")?),"moves":["e2e4","e7e5","g1f3"]}],
                "destination":{"kind":"new"}});
            // Twelve distinct branches exceed the former 128-change ceiling.
            command["variations"] = json!(["e7e5","e7e6","a7a6","a7a5","b7b6","b7b5","d7d6","d7d5","g7g6","g7g5","h7h6"]
                .map(|reply| json!({"fen":command["route"]["fen"],"moves":["e2e4",reply,"g1f3"]})));
            let post = |body: &Value| client.post(&url).json(body).send();
            let response = post(&command).await?;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(response.json::<Value>().await?["code"], "invalid_opening_save");
            command["request"] = json!("eace5c18-d44c-40e1-a871-41c9478497e0");
            let mut absent_dataset = command.clone();
            absent_dataset.as_object_mut().unwrap().remove("dataset");
            assert_eq!(post(&absent_dataset).await?.status(), StatusCode::BAD_REQUEST);
            let db = Database::read(&database)?;
            assert_eq!(db.query_row("SELECT count(*) FROM openings", [], |row| row.get::<_, usize>(0))?, 0);
            drop(db);
            let accepted: Value = post(&command).await?.error_for_status()?.json().await?;
            let book = accepted["repertoire"]["id"].as_str().context("saved repertoire")?;
            let db = Database::read(&database)?;
            assert_eq!(db.query_row("SELECT count(*) FROM openings WHERE repertoire_id=?1", [book], |row| row.get::<_, usize>(0))?, 12);
            // The receipt must be durable even with the maintenance worker stopped.
            assert_eq!(db.query_row("SELECT count(*) FROM opening_addition WHERE published=1",[],|r|r.get::<_,usize>(0))?,1);
            let (stop, shutdown) = tokio::sync::watch::channel(false);
            let (wake,worker) = opening_reply_job::start(database.clone(), writer.clone(), shutdown)?;
            for _ in 0..200 {
                if !db.query_row("SELECT EXISTS(SELECT 1 FROM opening_addition)",[],|r|r.get::<_,bool>(0))? { break; }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            stop.send_replace(true);
            wake.notify();
            worker.join().expect("opening projection worker");
            assert_eq!(db.query_row("SELECT count(*) FROM current_opening_cards c JOIN prepared_queue q ON q.card_id=c.id WHERE c.repertoire_id=?1 AND q.active", [book], |row| row.get::<_,usize>(0))?,13);
            assert_eq!(db.query_row("SELECT count(*) FROM opening_addition", [], |row|row.get::<_,usize>(0))?,0);
            let identity = serde_json::from_value::<SaveOpening>(command.clone())?.identity()?.context("receipt identity")?;
            assert!(identity.replay(&db)?.is_some());
            drop(db);
            assert_eq!(post(&command).await?.error_for_status()?.json::<Value>().await?, accepted);
            Ok::<_, anyhow::Error>(())
        }.await;
        server.abort();
        writer.close();
        result
    }

    #[tokio::test]
    async fn reply_replacement_preview_reports_both_branches_and_withholds_blind_routes() -> Result<()> {
        let _preview = TACTIC_PREVIEW_TEST.lock().await;
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("opening-reply-preview.sqlite3");
        let db = Database::init(&database)?;
        let dataset = db::dataset(&db)?;
        let prefix = ["e2e4", "c7c5", "g1f3", "b8c6"];
        let proposed = [&prefix[..], &["c2c3"]].concat();
        let old_line = [&prefix[..], &["b1c3", "g8f6", "f1b5"]].concat();
        let other_line = [&prefix[..], &["b1c3", "e7e6", "d2d4"]].concat();
        let save = |name: &str, moves: &[&str], book: Option<&str>| {
            catalog::save_opening(&db, &catalog::OpeningInput {
                name: name.into(), color: "white".into(), start_at: 0,
                route: chess::Route { fen: "".into(), moves: moves.iter().map(ToString::to_string).collect() },
            }, book)
        };
        let book = save("Nc3 and Nf6", &old_line, None)?;
        save("Nc3 and e6", &other_line, Some(&book))?;
        let d6 = ["e2e4", "c7c5", "g1f3", "d7d6", "d2d4"];
        save("d6 survives", &d6, Some(&book))?;
        let paging_root = [&prefix[..], &["b1c3", "d7d6", "f1b5"]].concat();
        let paging_book = save("Paging book", &paging_root, None)?;
        assert_ne!(paging_book, book);
        let earlier_conflict = save("Another root", &["d2d4", "d7d5", "c2c4"], None)?;
        let black_book = catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Black against the Sicilian".into(),
            color: "black".into(),
            start_at: 0,
            route: chess::Route { fen: "".into(), moves: old_line.iter().map(ToString::to_string).collect() },
        }, None)?;
        // More than one page's worth of public and protected continuations.
        for common in [&old_line[..5], &d6[..]] {
            let route = chess::Route { fen: "".into(), moves: common.iter().map(ToString::to_string).collect() };
            let board = chess::board_at(&route, route.moves.len())?;
            let replies = chess::legal(&board);
            assert!(replies.len() > 20);
            for reply in replies {
                let mut route = route.clone();
                route.moves.push(reply);
                let board = chess::board_at(&route, route.moves.len())?;
                let next = if route.moves[5] == "d7d6" && common == &old_line[..5] {
                    "f1b5".into()
                } else {
                    let Some(next) = chess::legal(&board).into_iter().next() else { continue };
                    next
                };
                route.moves.push(next);
                if route.moves.iter().map(String::as_str).eq(paging_root.iter().copied()) {
                    continue;
                }
                let moves: Vec<_> = route.moves.iter().map(String::as_str).collect();
                save("Paged continuation", &moves, Some(&paging_book))?;
            }
        }
        let root = Arc::new(Runtime::new(database.clone(), writer::Writer::start(db, None)?, None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server = tokio::spawn(axum::serve(listener, router(directory.path(), port, root)).into_future());
        let result = async {
            let client = reqwest::Client::builder().timeout(Duration::from_secs(3)).build()?;
            let post = async |path: &str, body: &Value| -> Result<Value> {
                Ok(client.post(format!("http://127.0.0.1:{port}/api/openings/{path}"))
                    .json(body).send().await?.error_for_status()?.json().await?)
            };
            let check = json!({"dataset":dataset,"moves":proposed,"start_at":4,
                "book":{"id":book,"color":"white"}});
            let selected = json!({"id":book,"color":"white"});
            let paged = json!({"id":paging_book,"color":"white"});
            let browse = async |moves: &[&str], selected: &Value| {
                post("browse", &json!({"dataset":dataset,"moves":moves,"book":selected})).await
            };
            assert_eq!(browse(&prefix, &selected).await?["books"][0]["next"], json!(["b1c3"]));
            assert_eq!(post("browse/anchor", &json!({"dataset":dataset,"moves":&old_line[..5],"book":selected})).await?["kind"], "covered");
            let before_page = browse(&prefix, &paged).await?;
            assert_eq!(before_page["books"][0]["next"], json!(["b1c3"]));
            assert!(before_page["books"][0].get("lines").is_none());
            let mixed = browse(&prefix[..3], &paged).await?;
            let conflict = post("browse/conflict", &check).await?;
            assert_eq!(conflict["saved"], "b1c3");
            assert_eq!(conflict["proposed"], "c2c3");
            let witness = &conflict["witness"];
            assert_eq!(witness["route"]["moves"], json!(&old_line[..5]));
            let edit = json!({"dataset":dataset,"line_id":witness["line_id"],"revision":witness["revision"],
                "ply":witness["ply"],"movement":"c2c3","request":"80101c99-a004-48b3-8063-60d14daf1a01"});
            let ready = post("edit/preview", &edit).await?;
            assert_eq!(ready["kind"], "ready");
            let affected = ready["affected"].as_array().unwrap();
            assert_eq!(affected.len(), 2);
            for (name, route) in [("Nc3 and Nf6", &old_line), ("Nc3 and e6", &other_line)] {
                let line = affected.iter().find(|line| line["name"] == name).unwrap();
                assert_eq!(line["route"]["moves"], json!(route));
                assert_eq!(line["keep"], 4);
            }
            let mut fixture = Database::open(&database)?;
            let tx = fixture.transaction()?;
            let route = chess::Route {
                fen: "".into(), moves: prefix.iter().map(ToString::to_string).collect(),
            };
            let blind_route = chess::Route {
                fen: chess::fen(&chess::board_at(&route, prefix.len())?),
                moves: vec!["b1c3".into()],
            };
            let puzzle = catalog::apply_authored_tactic(&tx, &catalog::prepare_tactic(catalog::TacticInput {
                name: "Blind fixture", route: &blind_route, answers: &blind_route.moves, source: None,
            })?, None)?;
            tactic_capture::bind_solution(&tx, &puzzle)?;
            study_store::issue(&tx, Some((&puzzle.id, "tactic")))?;
            tx.commit()?;
            let hidden_check = json!({"kind":"withheld"});
            for selection in [&selected, &Value::Null] {
                let at_reply = browse(&prefix, selection).await?;
                let visible = at_reply["books"].as_array().unwrap();
                assert!(visible.iter().any(|row| row["repertoire"]["example_line"] == "Nc3 and Nf6"));
                if selection.is_null() {
                    assert!(visible.iter().any(|row| row["repertoire"]["example_line"] == "Paging book"));
                }
                assert_eq!(at_reply["replies_withheld"], true);
                assert_eq!(browse(&old_line[..5], selection).await?, at_reply);
                assert_eq!(browse(&proposed, selection).await?, at_reply);
                for row in at_reply["books"].as_array().unwrap() {
                    assert_eq!(row["next"], json!([]));
                    assert!(row.get("lines").is_none());
                    assert!(row["more_lines"].is_null());
                }
            }
            for guess in [&old_line[..5], &proposed[..]] {
                assert_eq!(post("browse/anchor",
                    &json!({"dataset":dataset,"moves":guess,"book":selected})).await?, hidden_check);
            }
            assert_eq!(browse(&prefix, &paged).await?["books"][0]["next"], json!([]));
            let public_page = browse(&prefix[..3], &paged).await?;
            assert_eq!(public_page["replies_withheld"], false);
            assert_ne!(public_page["disclosure_basis"], mixed["disclosure_basis"]);
            assert_eq!(post("browse", &json!({
                "dataset":dataset,"moves":&prefix[..3],"after":paged,
                "disclosure_basis":mixed["disclosure_basis"],
            })).await?, json!({"kind":"changed"}), "all-repertoires paging also requires the current basis");
            assert!(public_page["books"][0]["next"].as_array().unwrap().contains(&json!("d7d6")));
            assert!(public_page["books"][0].get("lines").is_none());
            assert!(public_page["books"][0].get("more_lines").is_none());
            assert!(!public_page.to_string().contains("b1c3"));
            assert_eq!(post("browse/conflict", &check).await?, hidden_check);
            let mut matching = check;
            matching["moves"] = json!(&old_line[..5]);
            assert_eq!(post("browse/conflict", &matching).await?, hidden_check);
            for proposal in [&old_line[..5], &proposed[..]] {
                for (id, color, start_at) in [
                    (&book, "white", proposal.len()),
                    (&black_book, "black", 0),
                    (&earlier_conflict, "white", 0),
                ] {
                    assert_eq!(post("browse/conflict", &json!({
                        "dataset":dataset,"moves":proposal,"start_at":start_at,
                        "book":{"id":id,"color":color},
                    })).await?, hidden_check, "protected routes have the same response before comparison");
                }
            }
            assert_eq!(post("browse/conflict", &json!({
                "dataset":dataset,"moves":d6,"start_at":0,"book":selected,
            })).await?, json!({"kind":"clear"}));
            let protected = post("edit/preview", &edit).await?;
            assert_eq!(protected, json!({"kind":"blind"}),
                "a withheld preview cannot provide a verifier for the saved answer");
            let mut matching_edit = edit;
            matching_edit["movement"] = json!("b1c3");
            assert_eq!(post("edit/preview", &matching_edit).await?, protected);
            assert_eq!(db::dataset(&fixture)?, dataset);
            Ok(())
        }.await;
        server.abort();
        result
    }

    #[tokio::test]
    async fn personal_tactic_rename_preserves_learning_and_replays_without_engine() -> Result<()> {
        // Bind the two addressed capabilities before dispatching the route.
        let binding = include_str!("application.rs")
            .split_once("struct ReplacePersonalTactic {").unwrap().1
            .split_once('}').unwrap().0.split_whitespace().collect::<String>();
        assert!(binding.contains("preparation:study_storage::TacticEditPreparation,"));
        assert!(!binding.contains("PathBuf"));
        let _preview = TACTIC_PREVIEW_TEST.lock().await;
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("personal-tactic-rename.sqlite3");
        let mut db = Database::init(&database)?;
        let dataset = db::dataset(&db)?;
        let route = chess::Route {
            fen: chess::fen(&chess::position("")?),
            moves: vec!["e2e4".into()],
        };
        let tx = db.transaction()?;
        let puzzle = catalog::apply_authored_tactic(
            &tx,
            &catalog::prepare_tactic(catalog::TacticInput {
                name: "Original",
                route: &route,
                answers: &route.moves,
                source: None,
            })?,
            None,
        )?;
        tactic_capture::bind_solution(&tx, &puzzle)?;
        let published = full_line_store::published_version(&tx, &puzzle.id)?.unwrap();
        let version = card_revision::tactic_version(Some(&published), "");
        study_marks::mark(&tx, &puzzle.id, &version)?;
        tx.execute("INSERT INTO learning VALUES (?1,1,5,10,20)", [&puzzle.id])?;
        study_store::issue(&tx, Some((&puzzle.id, "tactic")))?;
        tx.commit()?;

        let app = Arc::new(Runtime::new(
            database.clone(),
            writer::Writer::start(db, None)?,
            None,
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server =
            tokio::spawn(axum::serve(listener, router(directory.path(), port, app)).into_future());
        let result = async {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(3))
                .build()?;
            let url = format!("http://127.0.0.1:{port}/api/tactics/replace");
            let post = |body: &Value| client.post(&url).json(body).send();
            let input = json!({
                "dataset":dataset,"request":"80101c99-a004-48b3-8063-60d14daf1a01",
                "name":"  New title  ","pgn":"1. e4 *",
                "target":{"card":puzzle.id,"version":version},
            });
            let mut other = input.clone();
            other["pgn"] = json!("1. d4 *");
            let matching = post(&input).await?;
            let different = post(&other).await?;
            assert_eq!(matching.status(), StatusCode::CONFLICT);
            assert_eq!(different.status(), matching.status());
            let blind = matching.json::<Value>().await?;
            assert_eq!(blind["code"], "card_answer_hidden");
            assert_eq!(different.json::<Value>().await?, blind);
            client
                .post(format!("http://127.0.0.1:{port}/api/study/card-action"))
                .json(&json!({
                    "dataset":dataset,"request":"80101c99-a004-48b3-8063-60d14daf1a04",
                    "action":{"kind":"open_authoring","target":input["target"],
                        "activity":blind["activity"],"authorization":blind["authorization"]},
                }))
                .send()
                .await?
                .error_for_status()?;
            let first = post(&input)
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            assert_eq!(first, json!({"kind":"renamed","target":input["target"]}));
            let replay = post(&input)
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            assert_eq!(replay, first);

            let mut stale = input.clone();
            stale["request"] = json!("80101c99-a004-48b3-8063-60d14daf1a02");
            stale["target"]["version"] = json!("puzzle:old");
            stale["name"] = json!("Stale name");
            let response = post(&stale).await?;
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert_eq!(
                response.json::<Value>().await?["code"],
                "stale_card_version"
            );

            let mut changed = input.clone();
            changed["request"] = json!("80101c99-a004-48b3-8063-60d14daf1a03");
            changed["pgn"] = json!("1. e4 (1. d4) *");
            assert_eq!(
                post(&changed).await?.status(),
                StatusCode::SERVICE_UNAVAILABLE
            );

            let db = Database::read(&database)?;
            assert_eq!(catalog::tactics(&db, "")?[0].name, "New title");
            assert_eq!(
                catalog::card_editor_basis(&db, &puzzle.id)?.unwrap().title,
                "New title"
            );
            assert_eq!(
                full_line_store::published_version(&db, &puzzle.id)?,
                Some(published)
            );
            assert_eq!(
                db.query_row("SELECT card,version FROM study_card_marks", [], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?,
                (puzzle.id.clone(), version)
            );
            assert_eq!(
                db.query_row("SELECT card_id,due_at FROM learning", [], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })?,
                (puzzle.id, 20)
            );
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM study_card_action_receipts",
                    [],
                    |row| row.get::<_, i64>(0)
                )?,
                2
            );
            Ok(())
        }
        .await;
        server.abort();
        result
    }

    #[tokio::test]
    async fn tactical_study_acceptance_and_resume_do_not_read_catalog_titles() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        let _admission = db::interactive::study::CURRENT_STUDY_TEST.lock().await;
        for (played, grade, remove_membership) in [
            (Some("e2e4"), "Good", false),
            (Some("d2d4"), "Again", false),
            (None, "Again", true),
        ] {
            let root = tempfile::tempdir()?;
            let path = root.path().join("study.sqlite3");
            let mut db = Database::init(&path)?;
            let dataset = db::dataset(&db)?;
            let fen = chess::fen(&chess::position("")?);
            db.execute(
                r#"INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                 VALUES('t','tactic',CAST(x'ff' AS TEXT),'white',?1,'t','["e2e4"]')"#,
                [&fen],
            )?;
            while !queue_store::seed_batch(&mut db)? {}
            daily_store::prepare_test_day(&mut db, chrono::Utc::now().timestamp())?;
            db.flush_prepared_statement_cache();
            db.authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Read {
                    table_name: "cards",
                    column_name: "title" | "title_after_answer",
                }
                | AuthAction::Read {
                    table_name:
                        "opening_catalog_head"
                        | "opening_catalog_reply"
                        | "opening_order"
                        | "opening_next_study_day",
                    ..
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }));
            let writer = writer::Writer::start(db, None)?;
            let app = Arc::new(Runtime::new(path.clone(), writer.clone(), None));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let server = tokio::spawn(
                axum::serve(listener, router(root.path(), addr.port(), app)).into_future(),
            );
            let result: Result<()> = async {
                let client = reqwest::Client::builder()
                    .timeout(Duration::from_secs(3))
                    .build()?;
                let origin = format!("http://{addr}/api/study");
                let next = || {
                    client
                        .post(format!("{origin}/next"))
                        .json(&json!({"dataset":dataset}))
                        .send()
                };
                let current = || client.get(&origin).send();
                let issued = next().await?.error_for_status()?.json::<Value>().await?;
                assert_eq!(issued["title"], "");
                assert_eq!(issued["kind"], "tactic");
                assert_eq!(
                    current().await?.error_for_status()?.json::<Value>().await?,
                    issued
                );
                assert_eq!(
                    next().await?.error_for_status()?.json::<Value>().await?,
                    issued
                );
                let attempt = issued["attempt"].as_i64().expect("issued attempt");
                let title = |key: &str, address: i64| {
                    client
                        .get(format!("{origin}/tactic-title"))
                        .query(&[
                            ("dataset", key.to_owned()),
                            ("attempt", address.to_string()),
                        ])
                        .send()
                };
                assert_eq!(
                    title(&dataset, attempt)
                        .await?
                        .error_for_status()?
                        .json::<Value>()
                        .await?,
                    Value::Null
                );
                let stale = title("wrong-dataset", attempt).await?;
                assert_eq!(stale.status(), StatusCode::CONFLICT);
                assert_eq!(stale.json::<Value>().await?["code"], "stale_dataset");

                writer
                    .foreground(move |db| {
                        db.execute("UPDATE cards SET title_after_answer=1 WHERE id='t'", [])?;
                        if remove_membership {
                            db.execute("DELETE FROM prepared_queue WHERE card_id='t'", [])?;
                        }
                        Ok(())
                    })
                    .await?;
                let intent = json!({"attempt":attempt,"dataset":dataset,"played":played});
                let send_answer = || client.post(format!("{origin}/answer")).json(&intent).send();
                let title_slot = optional_read::Reader::TacticTitle.slot().acquire().await?;
                let unavailable = title(&dataset, attempt).await?;
                assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
                assert_eq!(
                    unavailable.json::<Value>().await?["code"],
                    "view_unavailable"
                );
                let accepted = send_answer()
                    .await?
                    .error_for_status()?
                    .json::<Value>()
                    .await?;
                assert_eq!(accepted["rating"], grade);
                assert!(accepted.get("feedback_title").is_none());
                let writes = || writer.foreground(|db| Ok(db.total_changes()));
                let snapshot = writes().await?;
                assert_eq!(
                    send_answer()
                        .await?
                        .error_for_status()?
                        .json::<Value>()
                        .await?,
                    accepted
                );
                assert_eq!(
                    current().await?.error_for_status()?.json::<Value>().await?["result"],
                    accepted
                );
                assert_eq!(writes().await?, snapshot);
                drop(title_slot);

                let db = Database::read(&path)?;
                assert_eq!(
                    db.query_row("SELECT count(*) FROM learning WHERE card_id='t'", [], |r| r
                        .get::<_, i64>(0))?,
                    1
                );
                assert_eq!(
                    db.query_row(
                        "SELECT count(*) FROM queue_pending WHERE card_id='t'",
                        [],
                        |r| r.get::<_, i64>(0)
                    )?,
                    i64::from(grade == "Again")
                );
                let malformed = title(&dataset, attempt).await?.error_for_status()?;
                assert_eq!(
                    malformed.headers()[reqwest::header::CACHE_CONTROL],
                    "no-store"
                );
                assert_eq!(malformed.json::<Value>().await?, Value::Null);
                for candidate in ["Elsewhere".to_owned(), "é".repeat(2049)] {
                    let expected = if candidate.len() <= 4096 {
                        json!(&candidate)
                    } else {
                        Value::Null
                    };
                    writer
                        .foreground(move |db| {
                            db.execute("UPDATE cards SET title=?1 WHERE id='t'", [candidate])?;
                            Ok(())
                        })
                        .await?;
                    assert_eq!(
                        title(&dataset, attempt)
                            .await?
                            .error_for_status()?
                            .json::<Value>()
                            .await?,
                        expected
                    );
                    assert_eq!(
                        title(&dataset, attempt + 1)
                            .await?
                            .error_for_status()?
                            .json::<Value>()
                            .await?,
                        Value::Null
                    );
                    assert_eq!(
                        send_answer()
                            .await?
                            .error_for_status()?
                            .json::<Value>()
                            .await?,
                        accepted
                    );
                }
                Ok(())
            }
            .await;
            server.abort();
            result?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn study_current_and_opening_label_have_independent_admission() -> Result<()> {
        let _admission = db::interactive::study::CURRENT_STUDY_TEST.lock().await;
        let root = tempfile::tempdir()?;
        let database = root.path().join("study.sqlite3");
        let mut db = Database::init(&database)?;
        // Force a real reader lock on the disposable database after the journey.
        db.pragma_update(None, "journal_mode", "DELETE")?;
        let dataset = db::dataset(&db)?;
        catalog::save_opening(
            &db,
            &serde_json::from_value(json!({
                "name":"Fixture",
                "color":"white",
                "route":{"fen":"", "moves":["e2e4", "e7e5", "g1f3"]}
            }))?,
            None,
        )?;
        queue_store::seed_batch(&mut db)?;
        daily_store::prepare_test_day(&mut db, chrono::Utc::now().timestamp())?;
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let deny_name = Arc::new(AtomicBool::new(false));
        let name_reads = Arc::new(AtomicUsize::new(0));
        db.authorizer(Some({
            let deny_name = deny_name.clone();
            let name_reads = name_reads.clone();
            move |context: AuthContext<'_>| {
                if matches!(
                    context.action,
                    AuthAction::Read {
                        table_name: "repertoire_choices",
                        column_name: "example_line",
                    }
                ) {
                    name_reads.fetch_add(1, Ordering::Relaxed);
                    if deny_name.load(Ordering::Relaxed) {
                        return Authorization::Deny;
                    }
                }
                Authorization::Allow
            }
        }));
        db.busy_timeout(Duration::from_millis(400))?;
        let writer = writer::Writer::start(db, None)?;
        let app = Arc::new(Runtime::new(database.clone(), writer.clone(), None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server = tokio::spawn(
            axum::serve(listener, router(root.path(), port, app.clone())).into_future(),
        );
        let phone = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let private_label = format!("http://{}/api/study/opening-label", phone.local_addr()?);
        const HOST: &str = "lean.example.ts.net:10000";
        const ORIGIN: &str = "https://lean.example.ts.net:10000";
        const LOGIN: &str = "owner@example.com";
        let private_server = tokio::spawn(
            axum::serve(
                phone,
                private_router(root.path(), private_web::Access::new(ORIGIN, LOGIN)?, app),
            )
            .into_future(),
        );
        let result = async {
            let client = reqwest::Client::builder().timeout(Duration::from_secs(3)).build()?;
            let origin = format!("http://127.0.0.1:{port}/api/study");
            let current = || client.get(&origin).send();
            let post = |path, body: Value| client.post(format!("{origin}/{path}")).json(&body).send();
            let label_read = |dataset: &str, run: i64| {
                client.get(format!("{origin}/opening-label")).query(&[("dataset", dataset), ("run", &run.to_string())]).send()
            };
            let label_slot = optional_read::Reader::OpeningLabel.slot().acquire().await?;
            for path in ["health", "context", "games/jobs"] {
                client
                    .get(format!("http://127.0.0.1:{port}/api/{path}"))
                    .send()
                    .await?
                    .error_for_status()?;
            }
            assert_eq!(current().await?.error_for_status()?.json::<Value>().await?, Value::Null);
            let issued: Value = post("next", json!({"after":null,"dataset":dataset}))
                .await?.error_for_status()?.json().await?;
            let run = issued["opening"]["run"].as_i64().expect("issued opening");
            assert!(issued["opening"].get("repertoire_label").is_none());
            assert_eq!(label_read(&dataset, run).await?.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(current().await?.error_for_status()?.json::<Value>().await?, issued);
            let after_issued = name_reads.load(Ordering::Relaxed);
            assert_eq!(after_issued, 0, "issuance must not read names");
            deny_name.store(true, Ordering::Relaxed);
            assert_eq!(post("next", json!({"after":null,"dataset":dataset})).await?
                .error_for_status()?.json::<Value>().await?, issued);
            let after_denied = name_reads.load(Ordering::Relaxed);
            assert_eq!(after_denied, after_issued, "resumed Next must not read the optional name");
            assert_eq!(writer.foreground(|db| Ok(db.pragma_query_value(None, "busy_timeout", |r| r.get::<_, u64>(0))?)).await?, 400);
            let mut queue_settings: Value = client
                .get(format!("http://127.0.0.1:{port}/api/settings/new-openings"))
                .send().await?.error_for_status()?.json().await?;
            queue_settings["paused"] = json!(true);
            queue_settings["ordering"] = json!("standard");
            client
                .post(format!("http://127.0.0.1:{port}/api/settings/new-openings"))
                .json(&queue_settings)
                .send()
                .await?
                .error_for_status()?;
            let intent = json!({"dataset":dataset,"run":run,"revision":0,"action":{"kind":"play","movement":"e2e4"}});
            let accepted: Value = post("opening-line", intent.clone()).await?.error_for_status()?.json().await?;
            assert_ne!(accepted["view"]["opening"]["revision"], issued["opening"]["revision"]);
            assert!(accepted["view"]["opening"].get("repertoire_label").is_none());
            assert_eq!(post("opening-line", intent).await?.error_for_status()?.json::<Value>().await?, accepted);
            assert_eq!(name_reads.load(Ordering::Relaxed), after_denied, "accept and replay must not read labels");
            deny_name.store(false, Ordering::Relaxed);
            drop(label_slot);

            assert_eq!(label_read(&dataset, run).await?.error_for_status()?.json::<Value>().await?, "Fixture");
            assert_eq!(label_read("other-dataset", run).await?.error_for_status()?.json::<Value>().await?, Value::Null);
            assert_eq!(label_read(&dataset, run + 1).await?.error_for_status()?.json::<Value>().await?, Value::Null);

            let private = client.get(private_label)
                .header("host", HOST)
                .header("x-forwarded-host", HOST)
                .header("x-forwarded-proto", "https")
                .header("tailscale-user-login", LOGIN)
                .query(&[("dataset", &dataset), ("run", &run.to_string())])
                .send().await?.error_for_status()?;
            assert_eq!(private.headers()[axum::http::header::CACHE_CONTROL], "no-store");
            assert_eq!(private.json::<Value>().await?, "Fixture");

            let lock = Database::open(&database)?;
            lock.execute("UPDATE repertoire_choices SET example_line=CAST(X'80' AS TEXT)", [])?;
            let stored_view = accepted["view"].clone();
            assert_eq!(current().await?.error_for_status()?.json::<Value>().await?, stored_view);
            lock.execute("UPDATE repertoire_choices SET example_line='Fixture'", [])?;
            lock.execute_batch("BEGIN EXCLUSIVE")?;
            let response = current().await?;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let diagnostic = response.headers()["x-tempo-read-diagnostic"].to_str()?;
            assert!(diagnostic.starts_with("reader=CurrentStudy stage="));
            assert!(diagnostic.contains("reason=unavailable"));
            let sqlite_code = diagnostic
                .split_ascii_whitespace()
                .find_map(|field| field.strip_prefix("sqlite_code="))
                .context("missing SQLite extended result code")?
                .parse::<i32>()?;
            assert_eq!(sqlite_code & 0xff, rusqlite::ffi::SQLITE_BUSY);
            assert_eq!(response.json::<Value>().await?, json!({
                "code":"view_unavailable", "error":"This view is temporarily unavailable."
            }));
            lock.execute_batch("ROLLBACK")?;
            let resumed = current().await?.error_for_status()?.json::<Value>().await?;
            assert_eq!(label_read(&dataset, run).await?.error_for_status()?.json::<Value>().await?, "Fixture");
            assert_eq!(resumed, accepted["view"]);
            let revision = accepted["view"]["opening"]["revision"].as_i64().expect("accepted revision");
            post("opening-line", json!({
                "dataset":dataset,"run":run,"revision":revision,"action":{"kind":"leave"}
            })).await?.error_for_status()?;
            let preparing = post("next", json!({"after":null,"dataset":dataset})).await?;
            assert_eq!(preparing.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(preparing.json::<Value>().await?["code"], "study_preparing");
            Ok(())
        }.await;
        server.abort();
        private_server.abort();
        result
    }

    #[test]
    fn routed_required_reads_survive_optional_dispatch_deadline() -> Result<()> {
        use optional_read::Reader;
        use tokio::sync::oneshot;

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()?
            .block_on(async {
                let _admission = db::interactive::study::CURRENT_STUDY_TEST.lock().await;
                let root = tempfile::tempdir()?;
                let database = root.path().join("read-deadlines.sqlite3");
                let connection = Database::init(&database)?;
                let dataset = db::dataset(&connection)?;
                let writer = writer::Writer::start(connection, None)?;
                let app = Arc::new(Runtime::new(database.clone(), writer, None));
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
                let port = listener.local_addr()?.port();
                let server = tokio::spawn(
                    axum::serve(listener, router(root.path(), port, app)).into_future(),
                );
                let result = async {
                    let mut occupied = Vec::new();
                    for reader in [
                        Reader::OpeningLabel, Reader::CoverageStudied,
                        Reader::TacticForEdit, Reader::OpeningForEdit,
                        Reader::OpeningBrowserConflict, Reader::OpeningBrowserAnchor,
                    ] {
                        let (started, running) = oneshot::channel();
                        let (release, held) = oneshot::channel::<()>();
                        let database = database.clone();
                        let task = tokio::spawn(optional_read::project_before(
                            reader, database, Instant::now() + Duration::from_secs(3),
                            optional_read::VM_BUDGET,
                            move |_, _| {
                                let _ = started.send(());
                                let _ = held.blocking_recv();
                                Ok(())
                            },
                            optional_read::encode,
                        ));
                        tokio::time::timeout(Duration::from_secs(1), running).await??;
                        occupied.push((release, task));
                    }
                    let http = reqwest::Client::builder()
                        .timeout(Duration::from_secs(3))
                        .build()?;
                    let origin = format!("http://127.0.0.1:{port}");
                    let get = |path: &str| http.get(format!("{origin}/api/{path}")).send();

                    let queued: Vec<_> = [
                        "openings/repertoires", "tactics/capture-context", "games", "tactics/packs",
                        "games/jobs", "settings/new-openings", "study/counts", "settings",
                    ].into_iter().map(|path| tokio::spawn(get(path))).collect();
                    tokio::time::timeout(Duration::from_millis(500), async {
                        while !Reader::primary_queue_full() {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .context("the eight HTTP requests must occupy the primary queue")?;
                    let duplicate = get("openings/repertoires").await?;
                    assert_eq!(duplicate.status(), StatusCode::SERVICE_UNAVAILABLE);
                    assert!(duplicate.headers()["x-tempo-read-diagnostic"].to_str()?.contains("reason=admission_refused"));
                    let overflow = get("tactics").await?;
                    assert_eq!(overflow.status(), StatusCode::SERVICE_UNAVAILABLE);
                    assert!(overflow.headers()["x-tempo-read-diagnostic"].to_str()?.contains("reason=queue_full"));

                    let correction_count = get("study/opening-corrections").await?;
                    assert_eq!(correction_count.status(), StatusCode::SERVICE_UNAVAILABLE);
                    assert_eq!(correction_count.json::<Value>().await?["code"], "view_unavailable");

                    let (study, context) = tokio::join!(get("study"), get("context"));
                    assert_eq!(study?.error_for_status()?.json::<Value>().await?, Value::Null);
                    assert_eq!(context?.error_for_status()?.json::<Value>().await?, json!({"dataset":dataset}));
                    for (release, task) in occupied {
                        let _ = release.send(());
                        task.await??;
                    }
                    for delivery in queued {
                        delivery.await??.error_for_status()?;
                    }

                    let correction_count = get("study/opening-corrections")
                        .await?.error_for_status()?.json::<Value>().await?;
                    assert_eq!(correction_count["state"], "exact");
                    assert_eq!(correction_count["count"], 0);

                    Database::open(&database)?.execute("DELETE FROM metadata", [])?;
                    let response = http.get(format!("{origin}/api/context")).send().await?;
                    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
                    let diagnostic = response.headers()["x-tempo-read-diagnostic"].to_str()?;
                    assert!(
                        diagnostic.starts_with(
                            "reader=ApplicationContext stage=query reason=work_error "
                        )
                    );
                    assert_eq!(
                        response.json::<Value>().await?,
                        json!({"error":"The database operation failed. Try again."})
                    );
                    Ok(())
                }
                .await;
                server.abort();
                result
            })
    }

    #[tokio::test]
    async fn capture_context_cannot_occupy_application_context_capacity() -> Result<()> {
        let _admission = db::interactive::study::CURRENT_STUDY_TEST.lock().await;
        let root = tempfile::tempdir()?;
        let database = root.path().join("application-context.sqlite3");
        let connection = Database::init(&database)?;
        let dataset = db::dataset(&connection)?;
        let writer = writer::Writer::start(connection, None)?;
        let app = Arc::new(Runtime::new(database, writer, None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server =
            tokio::spawn(axum::serve(listener, router(root.path(), port, app)).into_future());
        let result = async {
            let capture = optional_read::Reader::CaptureContext.slot().try_acquire()?;
            let http = reqwest::Client::new();
            let origin = format!("http://127.0.0.1:{port}");
            let response = http.get(format!("{origin}/api/context")).send().await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.json::<Value>().await?, json!({"dataset":dataset}));
            let response = http
                .get(format!("{origin}/api/tactics/capture-context"))
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            drop(capture);
            let response = http
                .get(format!("{origin}/api/tactics/capture-context"))
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.json::<Value>().await?, json!({"dataset":dataset}));
            Ok(())
        }
        .await;
        server.abort();
        result
    }

    #[tokio::test]
    async fn games_worker_readiness_gates_only_new_games_work() -> Result<()> {
        let root = tempfile::tempdir()?;
        let database = root.path().join("games-startup.sqlite3");
        let database_connection = Database::init(&database)?;
        let repertoire = catalog::save_opening(
            &database_connection,
            &serde_json::from_value(json!({
                "name":"Fixture",
                "color":"white",
                "route":{"fen":"", "moves":["e2e4", "e7e5", "g1f3"]}
            }))?,
            None,
        )?;
        let pgn =
            "[White \"Learner\"]\n[Black \"Other\"]\n[Result \"1/2-1/2\"]\n\n1. e4 e5 1/2-1/2";
        let archived = games::archive_game(chess::parse_pgn(pgn, false, 1)?.remove(0)?, "Learner")?;
        let games::Acceptance::Added(game) = games::accept_game(&database_connection, &archived)?
        else {
            anyhow::bail!("fixture game was not archived");
        };
        let revision = catalog::authored_reply_revision(&database_connection, &repertoire)?;
        let dataset = db::dataset(&database_connection)?;
        let writer = writer::Writer::start(database_connection, None)?;
        let (ready, worker) = tokio::sync::watch::channel(false);
        let app = Arc::new(
            Runtime::new(
                database.clone(),
                writer,
                Some(uploads::Staging::start(&database)?),
            )
            .with_games_worker(worker),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server =
            tokio::spawn(axum::serve(listener, router(root.path(), port, app)).into_future());
        let result = async {
            let http = reqwest::Client::new();
            let origin = format!("http://127.0.0.1:{port}/api/");
            let get = |route: &str| http.get(format!("{origin}{route}")).send();
            let post = |route: &str, body| http.post(format!("{origin}{route}")).json(&body).send();
            let sync = || json!({"provider":"lichess","operation":"new"});
            let feedback_route = format!("games/archive/{game}/feedback/{repertoire}");
            let feedback = || json!({"dataset":dataset,"revision":revision});
            let unavailable = async |response: reqwest::Response| -> Result<()> {
                assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
                assert_eq!(
                    response.json::<Value>().await?["code"],
                    "games_worker_unavailable"
                );
                Ok(())
            };
            for route in ["health", "study", "games", "games/jobs"] {
                get(route).await?.error_for_status()?;
            }
            post("settings", json!({"lichess":"Learner"}))
                .await?
                .error_for_status()?;
            unavailable(post("games/jobs", sync()).await?).await?;
            unavailable(post(&feedback_route, feedback()).await?).await?;
            unavailable(post("games/jobs/42/retry", json!({})).await?).await?;
            unavailable(
                post(
                    "games/uploads",
                    json!({"dataset":dataset,"request":"aaaaaaaa-0000-4000-8000-000000000001","username":"Learner","pgn":"1. e4 *"}),
                )
                .await?,
            )
            .await?;

            let read = Database::read_with_busy_timeout(&database, std::time::Duration::ZERO)?;
            let jobs =
                || read.query_row("SELECT count(*) FROM jobs", [], |row| row.get::<_, i64>(0));
            assert_eq!(jobs()?, 0);
            ready.send_replace(true);
            let accepted = post("games/jobs", sync())
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            let comparison = post(&feedback_route, feedback())
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            assert_eq!(jobs()?, 2);
            drop(ready);
            let comparison_replay = post(&feedback_route, feedback())
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            assert_eq!(comparison_replay, comparison);
            let replay = post("games/jobs", sync())
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            assert_eq!(replay, accepted);
            unavailable(
                post(
                    "games/jobs",
                    json!({"provider":"archive","operation":"scan"}),
                )
                .await?,
            )
            .await?;
            for route in ["health", "study", "games", "games/jobs"] {
                get(route).await?.error_for_status()?;
            }
            assert_eq!(jobs()?, 2);
            Ok(())
        }
        .await;
        server.abort();
        result
    }

    #[tokio::test]
    async fn game_feedback_rejects_stale_datasets_before_reads_and_admission() -> Result<()> {
        let root = tempfile::tempdir()?;
        let stale_dataset = db::dataset(&Database::init(&root.path().join("previous.sqlite3"))?)?;
        let database = root.path().join("active.sqlite3");
        let db = Database::init(&database)?;
        let dataset = db::dataset(&db)?;
        assert_ne!(dataset, stale_dataset);
        let repertoire = catalog::save_opening(
            &db,
            &serde_json::from_value(json!({
                "name":"Fixture","color":"white",
                "route":{"fen":"","moves":["e2e4","e7e5","g1f3"]}
            }))?,
            None,
        )?;
        let revision = catalog::authored_reply_revision(&db, &repertoire)?;
        let pgn =
            "[White \"Learner\"]\n[Black \"Other\"]\n[Result \"1/2-1/2\"]\n\n1. e4 e5 1/2-1/2";
        let archived = games::archive_game(chess::parse_pgn(pgn, false, 1)?.remove(0)?, "Learner")?;
        let games::Acceptance::Added(game) = games::accept_game(&db, &archived)? else {
            anyhow::bail!("fixture game was not archived");
        };
        let writer = writer::Writer::start(db, None)?;
        let (_ready, worker) = tokio::sync::watch::channel(true);
        let app = Arc::new(Runtime::new(database.clone(), writer, None).with_games_worker(worker));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server =
            tokio::spawn(axum::serve(listener, router(root.path(), port, app)).into_future());
        let result = async {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(3))
                .build()?;
            let archive = format!("http://127.0.0.1:{port}/api/games/archive/{game}");
            let choices = format!("{archive}/repertoires");
            let opening = format!("{archive}/opening-review/{repertoire}");
            let comparison = format!("{archive}/feedback/{repertoire}");
            let get = |route: &str, dataset: &str| {
                client.get(route).query(&[("dataset", dataset)]).send()
            };
            let post = |dataset: &str| {
                client
                    .post(&comparison)
                    .json(&json!({"dataset":dataset,"revision":revision}))
                    .send()
            };
            let reader = Database::read(&database)?;
            let jobs = || {
                reader.query_row(
                    "SELECT count(*) FROM jobs WHERE operation='compare_game'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
            };
            let mut stale = Vec::new();
            for response in [
                get(&choices, &stale_dataset).await?,
                get(&opening, &stale_dataset).await?,
                get(&comparison, &stale_dataset).await?,
                post(&stale_dataset).await?,
            ] {
                let status = response.status();
                let reply: Value = response.json().await?;
                stale.push((status, reply["code"].clone()));
            }
            assert_eq!(
                (stale, jobs()?),
                (vec![(StatusCode::CONFLICT, json!("stale_dataset")); 4], 0),
                "stale replay must not read active feedback or admit a comparison"
            );
            for route in [&choices, &opening, &comparison] {
                assert_eq!(
                    client.get(route).send().await?.status(),
                    StatusCode::BAD_REQUEST
                );
                assert_eq!(get(route, &dataset).await?.status(), StatusCode::OK);
            }
            assert_eq!(
                client
                    .post(&comparison)
                    .json(&json!({"revision":revision}))
                    .send()
                    .await?
                    .status(),
                StatusCode::UNPROCESSABLE_ENTITY
            );
            assert_eq!(jobs()?, 0);
            assert_eq!(post(&dataset).await?.status(), StatusCode::OK);
            assert_eq!(jobs()?, 1);
            Ok::<_, anyhow::Error>(())
        }
        .await;
        server.abort();
        result
    }

    #[tokio::test]
    async fn external_opening_miss_routes_are_absent_from_private_web() -> Result<()> {
        const HOST: &str = "lean.example.ts.net:10000";
        const ORIGIN: &str = "https://lean.example.ts.net:10000";
        const LOGIN: &str = "owner@example.com";
        let root = tempfile::tempdir()?;
        let database = root.path().join("private.sqlite3");
        let app = Arc::new(Runtime::new(
            database.clone(),
            writer::Writer::start(Database::init(&database)?, None)?,
            Some(uploads::Staging::start(&database)?),
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let access = private_web::Access::new(ORIGIN, LOGIN)?;
        let server = tokio::spawn(
            axum::serve(listener, private_router(root.path(), access, app)).into_future(),
        );
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()?;
        let request = |method, path| {
            client
                .request(method, format!("http://{address}{path}"))
                .header("host", HOST)
                .header("x-forwarded-host", HOST)
                .header("x-forwarded-proto", "https")
                .header("tailscale-user-login", LOGIN)
                .header("origin", ORIGIN)
                .send()
        };
        assert!(
            request(reqwest::Method::GET, "/api/health")
                .await?
                .status()
                .is_success()
        );
        for (method, path) in [
            (reqwest::Method::GET, "/api/openings/book-backfill"),
            (reqwest::Method::POST, "/api/openings/book-backfill/prepare"),
            (reqwest::Method::POST, "/api/openings/book-backfill/apply"),
            (reqwest::Method::POST, "/api/openings/misses/preview"),
            (reqwest::Method::POST, "/api/openings/misses"),
            (
                reqwest::Method::GET,
                "/api/openings/misses/receipts/12345678-1234-1234-1234-000000000001",
            ),
            (
                reqwest::Method::GET,
                "/api/openings/introduction-priorities/1",
            ),
            (
                reqwest::Method::POST,
                "/api/openings/introduction-priorities/1/cancel",
            ),
        ] {
            assert_eq!(request(method, path).await?.status(), StatusCode::NOT_FOUND);
        }
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn private_browser_uses_shared_routes_under_existing_admission() -> Result<()> {
        let _admission = db::interactive::study::CURRENT_STUDY_TEST.lock().await;
        const HOST: &str = "lean.example.ts.net:10000";
        const ORIGIN: &str = "https://lean.example.ts.net:10000";
        const LOGIN: &str = "owner@example.com";
        let root = tempfile::tempdir()?;
        let database = root.path().join("mobile-browser.sqlite3");
        let connection = Database::init(&database)?;
        let dataset = db::dataset(&connection)?;
        let app = Arc::new(Runtime::new(
            database.clone(),
            writer::Writer::start(connection, None)?,
            None,
        ));
        let desktop = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = desktop.local_addr()?.port();
        let phone = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let private = format!("http://{}", phone.local_addr()?);
        let access = private_web::Access::new(ORIGIN, LOGIN)?;
        let desktop_server = tokio::spawn(
            axum::serve(desktop, router(root.path(), port, app.clone())).into_future(),
        );
        let private_server = tokio::spawn(
            axum::serve(phone, private_router(root.path(), access, app)).into_future(),
        );

        let result = async {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(3))
                .build()?;
            let localhost = format!("http://127.0.0.1:{port}");
            let forwarded = |method, path, login| {
                client
                    .request(method, format!("{private}/api/{path}"))
                    .header("host", HOST)
                    .header("x-forwarded-host", HOST)
                    .header("x-forwarded-proto", "https")
                    .header("tailscale-user-login", login)
            };
            let forks = format!("games/forks?dataset={dataset}");
            for path in [
                "context",
                "study",
                "study/opening-corrections",
                "openings/repertoires",
                "tactics",
                "games",
                &forks,
                "games/jobs",
                "settings",
                "settings/game-sync",
                "settings/new-openings",
                "settings/opening-playback",
                "settings/book-misses",
            ] {
                let phone = forwarded(reqwest::Method::GET, path, LOGIN)
                    .send()
                    .await?
                    .error_for_status()?;
                assert_eq!(
                    phone.headers()[axum::http::header::CACHE_CONTROL],
                    "no-store"
                );
                let desktop: Value = client
                    .get(format!("{localhost}/api/{path}"))
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                assert_eq!(phone.json::<Value>().await?, desktop, "{path}");
                if path == "context" {
                    assert_eq!(desktop, json!({ "dataset": dataset }));
                }
            }

            let pause = "settings/opening-playback";
            let read_pause = || client.get(format!("{localhost}/api/{pause}")).send();
            let save_pause =
                || forwarded(reqwest::Method::POST, pause, LOGIN).json(&json!({"delay_ms":325}));
            assert_eq!(
                forwarded(reqwest::Method::GET, "games", "other@example.com")
                    .send()
                    .await?
                    .status(),
                StatusCode::FORBIDDEN,
            );
            for request in [
                save_pause(),
                save_pause().header("origin", "https://other.example"),
                save_pause()
                    .header("origin", ORIGIN)
                    .header("tailscale-funnel-request", "true"),
                save_pause()
                    .header("origin", ORIGIN)
                    .header("tailscale-user-login", LOGIN),
                forwarded(reqwest::Method::POST, pause, "other@example.com")
                    .header("origin", ORIGIN)
                    .json(&json!({"delay_ms":325})),
            ] {
                assert_eq!(request.send().await?.status(), StatusCode::FORBIDDEN);
            }
            assert_eq!(
                forwarded(reqwest::Method::POST, pause, LOGIN)
                    .header("origin", ORIGIN)
                    .header("content-type", "application/json")
                    .body(" ".repeat(1025))
                    .send()
                    .await?
                    .status(),
                StatusCode::PAYLOAD_TOO_LARGE,
            );
            assert_eq!(
                read_pause()
                    .await?
                    .error_for_status()?
                    .json::<Value>()
                    .await?,
                json!({"delay_ms":100})
            );
            assert_eq!(
                save_pause()
                    .header("origin", ORIGIN)
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<Value>()
                    .await?,
                json!({"delay_ms":325}),
            );
            assert_eq!(
                read_pause()
                    .await?
                    .error_for_status()?
                    .json::<Value>()
                    .await?,
                json!({"delay_ms":325})
            );
            assert_eq!(
                forwarded(reqwest::Method::POST, "tactics", LOGIN)
                    .header("origin", ORIGIN)
                    .json(&json!({}))
                    .send()
                    .await?
                    .status(),
                StatusCode::METHOD_NOT_ALLOWED,
            );
            assert_eq!(
                client
                    .get(format!("{localhost}/api/study"))
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<Value>()
                    .await?,
                Value::Null,
            );
            Ok(())
        }
        .await;
        private_server.abort();
        desktop_server.abort();
        result
    }

    /// Exercise typed companion requests at the HTTP boundary with controlled scores.
    async fn fixture_engine(
        path: &Path,
        socket: PathBuf,
    ) -> Result<(
        u32,
        Arc<std::sync::atomic::AtomicU8>,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    )> {
        use std::{
            os::unix::fs::{MetadataExt, PermissionsExt},
            sync::atomic::{AtomicU8, AtomicUsize, Ordering},
        };
        use tactic_worker_protocol as wire;
        use tokio::io::{AsyncBufReadExt, BufReader};
        let parent = socket.parent().context("socket parent")?;
        std::fs::create_dir_all(parent)?;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        let owner = std::fs::metadata(path)?.uid();
        let listener = tokio::net::UnixListener::bind(socket)?;
        let behavior = Arc::new(AtomicU8::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let (mode, count) = (behavior.clone(), calls.clone());
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut input = String::new();
                if BufReader::new(&mut stream)
                    .read_line(&mut input)
                    .await
                    .is_err()
                {
                    continue;
                }
                let request: wire::EngineRequest = serde_json::from_str(&input).unwrap();
                count.fetch_add(1, Ordering::SeqCst);
                use wire::QuickRootsReply::*;
                let behavior = mode.load(Ordering::SeqCst);
                let reply = |fen: &str| match behavior {
                    1 => Busy {},
                    2 => TimedOut {},
                    3 => Incomplete {},
                    4 => Malformed {},
                    _ => {
                        let board = chess::position(fen).unwrap();
                        let lines = chess::legal(&board)
                            .into_iter()
                            .map(|first_move| {
                                let white = match (behavior, first_move.as_str()) {
                                    (7, "d2d4") => -400,
                                    (7 | 8, "e7e5") => 400,
                                    (_, "h7h5") => 850,
                                    (_, "e8d8") if fen.contains("R3") => 500,
                                    _ => 0,
                                };
                                wire::Root {
                                    first_move,
                                    score: wire::Score::Centipawns { white },
                                }
                            })
                            .collect();
                        Evaluated {
                            engine: "Stockfish deterministic fixture".into(),
                            depth: 9,
                            lines,
                        }
                    }
                };
                match request.mode {
                    wire::EngineMode::QuickRoots { .. } => {
                        if mode.load(Ordering::SeqCst) == 5
                            && request.fen.starts_with("6k1/6P1/7p/")
                        {
                            continue;
                        }
                        let _ = wire::send(&mut stream, &reply(&request.fen)).await;
                    }
                    wire::EngineMode::QuickRootPair { second_fen, .. } => {
                        if mode.load(Ordering::SeqCst) == 5 {
                            continue;
                        }
                        if mode.load(Ordering::SeqCst) == 1 {
                            use tokio::io::AsyncWriteExt;
                            let _ = stream.write_all(br#"{"status":"busy"}"#).await;
                            continue;
                        }
                        let response: wire::QuickRootPairReply = match reply(&request.fen) {
                            first @ Evaluated { .. } => wire::QuickRootPairReply::Compared {
                                frames: [first, reply(&second_fen)],
                            },
                            failure => wire::QuickRootPairReply::Failure(failure),
                        };
                        if mode.load(Ordering::SeqCst) == 6 {
                            let mut contradictory = serde_json::to_value(response).unwrap();
                            contradictory["status"] = json!("busy");
                            let _ = wire::send(&mut stream, &contradictory).await;
                        } else {
                            let _ = wire::send(&mut stream, &response).await;
                        }
                    }
                    _ => panic!("unexpected verification request"),
                }
            }
        });
        Ok((owner, behavior, calls, server))
    }

    #[tokio::test]
    async fn capture_verification_is_independent_of_a_held_browser_engine() -> Result<()> {
        let _engine_http = crate::http_analysis::ENGINE_HTTP_TEST.lock().await;
        use std::sync::atomic::Ordering::SeqCst;
        use tactic_worker_protocol as wire;
        use tokio::io::{AsyncBufReadExt, BufReader};

        async fn route<S>(mut router: S, request: Request) -> Result<Response>
        where
            S: axum::ServiceExt<Request, Response = Response, Error = std::convert::Infallible>,
        {
            Ok(router.call(request).await?)
        }

        async fn submit<S>(router: S, path: &str, input: Value) -> Result<(StatusCode, Value)>
        where
            S: axum::ServiceExt<Request, Response = Response, Error = std::convert::Infallible>,
        {
            let request = Request::post(path)
                .header("host", "127.0.0.1:0")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&input)?))?;
            let response = route(router, request).await?;
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024).await?;
            Ok((status, serde_json::from_slice(&bytes)?))
        }

        let _preview = TACTIC_PREVIEW_TEST.lock().await;
        let directory = tempfile::Builder::new().prefix("tv").tempdir_in("/tmp")?;
        let database = directory.path().join("fixture.sqlite3");
        let db = Database::init(&database)?;
        let dataset = db::dataset(&db)?;
        let (owner, _, calls, engine) =
            fixture_engine(&database, wire::verification_path(&database)).await?;
        let browser = tokio::net::UnixListener::bind(wire::engine_path(&database))?;
        let app = Arc::new(
            Runtime::new(database.clone(), writer::Writer::start(db, None)?, None)
                .with_test_engine(owner),
        );
        let router = router(Path::new("."), 0, app);
        const PATH: &str = "/api/openings/engine-moves";
        let fen = chess::fen(&chess::position("")?);
        let deep_request = json!({"fen": fen, "move_analysis": true});
        let post = |path: &'static str, input| submit(router.clone(), path, input);
        let request = |body| Request::post(PATH)
            .header("host", "127.0.0.1:0")
            .header("content-type", "application/json")
            .body(body);

        struct HeldBody(Option<tokio::sync::oneshot::Sender<()>>);

        impl http_body::Body for HeldBody {
            type Data = axum::body::Bytes;
            type Error = std::convert::Infallible;

            fn poll_frame(
                mut self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
                if let Some(started) = self.0.take() {
                    let _ = started.send(());
                }
                std::task::Poll::Pending
            }
        }

        let (started, reading) = tokio::sync::oneshot::channel();
        let stalled = request(axum::body::Body::new(HeldBody(Some(started))))?;
        let stalled = tokio::spawn(route(router.clone(), stalled));
        tokio::time::timeout(Duration::from_secs(2), reading).await??;
        let (status, busy) = tokio::select! {
            response = post(PATH, deep_request.clone()) => response?,
            accepted = browser.accept() => panic!("Saturated receive dispatched to the companion: {accepted:?}"),
        };
        assert_eq!(status, StatusCode::OK);
        assert_eq!(busy["status"], "busy");
        assert!(!stalled.is_finished());
        assert!(tokio::time::timeout(Duration::from_millis(40), browser.accept()).await.is_err());
        let response = tokio::time::timeout(Duration::from_secs(2), stalled).await???;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1024).await?;
        assert_eq!(serde_json::from_slice::<Value>(&bytes)?["status"], "unavailable");

        let retired = json!({"fen": fen, "roots": ["e2e4", "d2d4"]});
        let retired = request(axum::body::Body::from(serde_json::to_vec(&retired)?))?;
        let response = tokio::select! {
            response = route(router.clone(), retired) => response?,
            accepted = browser.accept() => panic!("Retired engine line request dispatched to the companion: {accepted:?}"),
        };
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);

        let browse = tokio::spawn(route(router.clone(), request(axum::body::Body::from(
            serde_json::to_vec(&deep_request)?))?));
        let (mut held, _) = tokio::time::timeout(Duration::from_secs(2), browser.accept()).await??;
        let mut frame = String::new();
        tokio::time::timeout(Duration::from_secs(2), BufReader::new(&mut held).read_line(&mut frame))
            .await
            .context("The optional engine request never arrived")??;
        let request: wire::EngineRequest = serde_json::from_str(&frame)?;
        assert!(matches!(request.mode, wire::EngineMode::MoveAnalysisRoots));
        let response = browse.await??;
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        use http_body_util::BodyExt;
        use tokio::io::AsyncWriteExt;
        let roots = || chess::legal(&chess::strict_position(&request.fen).unwrap()).into_iter()
            .map(|first_move| wire::Root { first_move, score: wire::Score::Centipawns { white: 0 } })
            .collect();
        let mut partial = wire::encode_frame(&wire::EngineReply::Evaluated {
            engine: "fixture".into(), depth: 8, lines: roots(),
        })?;
        partial.push(b'\n');
        held.write_all(&partial).await?;
        let first = tokio::time::timeout(Duration::from_secs(2), body.frame()).await?.unwrap()?;
        let first: Value = serde_json::from_slice(&first.into_data().unwrap())?;
        assert_eq!(first["depth"], 8);
        assert_eq!(first["lines"].as_array().unwrap().len(), 20);

        let command = json!({
            "dataset":dataset,
            "request":"00000000-0000-4000-8000-000000000001",
            "input":{"pgn":"1. e4 e5 2. Nf3 *","first_move_is_setup":false},
        });
        let (status, accepted) = post("/api/tactics/capture", command.clone()).await?;
        assert_eq!(status, StatusCode::OK, "{accepted}");
        assert!(accepted["id"].is_string());
        assert_eq!(calls.load(SeqCst), 1);

        let read = Database::read(&database)?;
        let version = || read.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0));
        let before = version()?;
        engine.abort();
        let (status, replay) = post("/api/tactics/capture", command).await?;
        assert_eq!(status, StatusCode::OK, "{replay}");
        assert_eq!(replay, accepted);
        assert_eq!(calls.load(SeqCst), 1);
        assert_eq!(version()?, before);
        wire::send(&mut held, &wire::EngineReply::Evaluated {
            engine: "fixture".into(),
            depth: 20,
            lines: chess::legal(&chess::strict_position(&request.fen)?).into_iter()
                .map(|first_move| wire::Root { first_move, score: wire::Score::Centipawns { white: 0 } })
                .collect(),
        }).await?;
        let final_frame = tokio::time::timeout(Duration::from_secs(2), body.frame()).await?.unwrap()?;
        let moves: Value = serde_json::from_slice(&final_frame.into_data().unwrap())?;
        assert_eq!(moves["status"], "evaluated");
        assert_eq!(moves["depth"], 20);
        assert_eq!(moves["lines"].as_array().unwrap().len(), 20);
        Ok(())
    }

    fn deny_import_provenance(
        context: rusqlite::hooks::AuthContext<'_>,
    ) -> rusqlite::hooks::Authorization {
        use rusqlite::hooks::{AuthAction, Authorization};
        match context.action {
            AuthAction::Read {
                table_name: "tactic_import_provenance",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }
    }

    #[tokio::test]
    async fn authored_capture_checks_all_solver_variations_independently_of_source_links() -> Result<()> {
        use std::sync::atomic::Ordering::SeqCst;

        async fn submit<S>(mut router: S, path: &str, command: Value) -> Result<(StatusCode, Value)>
        where
            S: axum::ServiceExt<Request, Response = Response, Error = std::convert::Infallible>,
        {
            let request = Request::builder()
                .method("POST")
                .uri(path)
                .header("host", "127.0.0.1:0")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&command)?))?;
            let response = router.call(request).await?;
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024).await?;
            Ok((status, serde_json::from_slice(&bytes)?))
        }

        let _preview = TACTIC_PREVIEW_TEST.lock().await;
        let directory = tempfile::Builder::new().prefix("tpi").tempdir_in("/tmp")?;
        let database = directory.path().join("fixture.sqlite3");
        let db = Database::init(&database)?;
        let dataset = db::dataset(&db)?;
        let (owner, behavior, calls, engine) =
            fixture_engine(&database, tactic_worker_protocol::verification_path(&database)).await?;
        let app = Arc::new(
            Runtime::new(database.clone(), writer::Writer::start(db, None)?, None)
                .with_test_engine(owner),
        );
        let router = router(Path::new("."), 0, app.clone());
        let command = |serial: usize, input| json!({
            "dataset":dataset,
            "request":format!("00000000-0000-4000-8000-{serial:012}"),
            "input":input,
        });
        let read = Database::read(&database)?;
        let version = || read.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0));
        let before = version()?;

        const PGN: &str = "1. e4 (1. d4) e5 2. Nf3 *";
        const CHAPTER: &str = "https://lichess.org/study/iu5BCtnV/Es7tMPbS";
        let mut serial = 0;
        // Both modes prefer e4 for White and defeat the black setup proposal.
        // Only the authored d4 variation's score differs.
        for mode in [7, 8] {
            behavior.store(mode, SeqCst);
            for (pgn, format) in [
                (PGN.to_owned(), None),
                (format!("[Link \"{CHAPTER}\"]\n\n{PGN}"), None),
                (format!("[ChapterURL \"{CHAPTER}\"]\n\n{PGN}"), Some("lichess_pgn")),
            ] {
                for (field, policy) in [
                    ("first_move_is_setup", json!(false)),
                    ("setup_default", json!("main_line_parity")),
                ] {
                    let mut input = json!({"pgn":pgn,"format":format});
                    input[field] = policy;
                    serial += 1;
                    let (status, reply) = submit(router.clone(), "/api/tactics/capture", command(serial, input)).await?;
                    if mode == 7 {
                        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{field} {pgn}: {reply}");
                        assert_eq!(reply["code"], "capture_inconclusive");
                    } else {
                        assert_eq!(status, StatusCode::OK, "{field} {pgn}: {reply}");
                        let answers: String = read.query_row(
                            "SELECT answers FROM cards WHERE id=?1",
                            [reply["id"].as_str().unwrap()],
                            |row| row.get(0),
                        )?;
                        assert_eq!(serde_json::from_str::<Value>(&answers)?, json!(["d2d4", "e2e4"]));
                    }
                }
            }
            if mode == 7 {
                assert_eq!(version()?, before, "rejected commands must publish nothing");
            }
        }
        assert_eq!(calls.load(SeqCst), serial);

        // An older explicit format selects the start when both frames are near-best.
        // Explicitly choosing the old Lichess convention also retains its main-line-only route.
        behavior.store(0, SeqCst);
        let mut latest = Value::Null;
        for (format, first_move) in [("lichess_pgn", "c2c4"), ("chess_com_puzzle", "e7e5")] {
            serial += 1;
            let input = json!({
                "pgn":format!("[Link \"{CHAPTER}\"]\n\n1. c4 (1. d4) e5 2. Nc3 *"),
                "format":format,
            });
            let (status, older) = submit(router.clone(), "/api/tactics/capture", command(serial, input)).await?;
            assert_eq!(status, StatusCode::OK, "{format}: {older}");
            assert_eq!(older["puzzle"]["route"]["moves"][0], first_move);
            let answers: String = read.query_row(
                "SELECT answers FROM cards WHERE id=?1",
                [older["id"].as_str().unwrap()],
                |row| row.get(0),
            )?;
            assert_eq!(serde_json::from_str::<Value>(&answers)?, json!([first_move]));
            latest = older["id"].clone();
        }
        let calls_before_study = calls.load(SeqCst);
        app.test_writer().submit(true, |db| {
            while !queue_store::seed_batch(db)? {}
            daily_store::prepare_test_day(db, chrono::Utc::now().timestamp())
        })?.wait().await?;
        let (status, response) = submit(
            router, "/api/study/next?source=captured", json!({"dataset":dataset})
        ).await?;
        assert_eq!(status, StatusCode::OK, "{response}");
        let attempt = response["attempt"].as_i64().context("missing issued attempt")?;
        assert_eq!(crate::study_store::test_attempt_card(&read, attempt)?, latest.as_str().unwrap());
        assert_eq!(calls.load(SeqCst), calls_before_study);
        engine.abort();
        Ok(())
    }

    #[tokio::test]
    async fn authored_pgn_import_normalizes_then_uses_the_existing_study_card() -> Result<()> {
        use std::sync::atomic::Ordering::SeqCst;

        let _preview = TACTIC_PREVIEW_TEST.lock().await;
        const PGN: &str = include_str!("../tests/fixtures/chesscom-2293026.pgn");
        const URL: &str = "https://www.chess.com/puzzles/problem/2293026";
        const FEN: &str = "r3k2r/3q1p2/8/p6p/P3pRn1/B1P5/3P3P/1N1QK3 w kq - 0 2";
        let directory = tempfile::Builder::new().prefix("tpi").tempdir_in("/tmp")?;
        let database = directory.path().join("fixture.sqlite3");
        let mut db = Database::init(&database)?;
        queue_store::seed_batch(&mut db)?;
        let (owner, engine_behavior, engine_calls, engine) =
            fixture_engine(&database, tactic_worker_protocol::verification_path(&database)).await?;
        let app = Arc::new(
            Runtime::new(
                database.clone(),
                writer::Writer::start(db, None)?,
                Some(uploads::Staging::start(&database)?),
            )
            .with_test_engine(owner),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server = tokio::spawn(
            axum::serve(listener, router(Path::new("."), port, app.clone())).into_future(),
        );
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()?;
        let base = format!("http://127.0.0.1:{port}/api");
        let post =
            |path: &str, body: Value| client.post(format!("{base}/{path}")).json(&body).send();

        let writes_busy = app.test_content_slots().try_acquire_many_owned(2)?;
        let detected: Value = post("tactics/import-options", json!({"pgn":PGN}))
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(
            detected,
            json!({"format":"chess_com_puzzle","source_url":URL})
        );
        let single: Value = post(
            "tactics/import-options",
            json!({"pgn":"1. d4 *","include_starts":true}),
        )
        .await?
        .error_for_status()?
        .json()
        .await?;
        assert_eq!(single["format"], "generic_pgn");
        assert_eq!(single["starts"].as_array().unwrap().len(), 1);
        assert_eq!(single["starts"][0]["setup"], false);
        assert_eq!(single["inferred_setup"], false);
        for (pgn, expected) in [
            (PGN, true),
            ("1. e4 {not a move} (1. d4 d5) e5 *", true),
            ("1. e4 {not a move} (1. d4 d5) e5 2. Nf3 *", false),
            (
                include_str!("../tests/fixtures/lichess-capture-chapter.pgn"),
                false,
            ),
        ] {
            for puzzle_url in [None, Some(URL)] {
                let preview: Value = post(
                    "tactics/import-options",
                    json!({"pgn":pgn,"puzzle_url":puzzle_url,"include_starts":true}),
                )
                .await?
                .error_for_status()?
                .json()
                .await?;
                assert_eq!(preview["inferred_setup"], expected, "{pgn}");
            }
        }
        assert_eq!(engine_calls.load(SeqCst), 0);
        drop(writes_busy);
        let read = Database::read(&database)?;
        let dataset = db::dataset(&read)?;
        for format in [
            None,
            Some("generic_pgn"),
            Some("lichess_pgn"),
            Some("chess_com_puzzle"),
        ] {
            let refused = post(
                "tactics/capture",
                json!({
                    "dataset":dataset,
                    "request":"00000000-0000-4000-8000-000000000014",
                    "input":{"pgn":"1. d4 *","format":format}
                }),
            )
            .await?;
            let status = refused.status();
            let body: Value = refused.json().await?;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{format:?}: {body}"
            );
            assert_eq!(body["code"], "capture_inconclusive");
        }
        assert_eq!(engine_calls.load(SeqCst), 0);
        assert_eq!(
            read.query_row("SELECT count(*) FROM tactic_capture_receipts", [], |row| {
                row.get::<_, i64>(0)
            })?,
            0
        );
        let saved: Value = post(
            "tactics",
            json!({"name":"Chess.com fixture","pgn":PGN,"format":"chess_com_puzzle"}),
        )
        .await?
        .error_for_status()?
        .json()
        .await?;
        let id = saved["id"].as_str().unwrap();
        let puzzle = &saved["puzzle"];
        assert_eq!(puzzle["id"], id);
        assert_eq!(puzzle["source_url"], URL);
        assert_eq!(puzzle["route"]["fen"], FEN);
        assert_eq!(
            puzzle["route"]["moves"],
            json!(["f4e4", "e8d8", "e4d4", "h8e8", "e1f1"])
        );

        let calls_before_study = engine_calls.load(SeqCst);
        engine_behavior.store(1, SeqCst);
        app.test_writer()
            .submit(true, |db| {
                db.authorizer(Some(deny_import_provenance));
                Ok(())
            })?
            .wait()
            .await?;
        app.test_writer()
            .submit(true, |db| {
                daily_store::prepare_test_day(db, chrono::Utc::now().timestamp())
            })?
            .wait()
            .await?;
        let attempt: Value = post("study/next", json!({"after":null}))
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(attempt["fen"], FEN);
        assert_eq!(attempt["color"], "white");
        let answer =
            json!({"attempt":attempt["attempt"],"dataset":attempt["dataset"],"played":"f4e4"});
        let graded: Value = post("study/answer", answer.clone())
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(graded["rating"], "Good");

        assert_eq!(engine_calls.load(SeqCst), calls_before_study);
        app.test_writer()
            .submit(true, |db| {
                db.authorizer(
                    None::<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization>,
                );
                Ok(())
            })?
            .wait()
            .await?;
        engine_behavior.store(0, SeqCst);

        let trimmed = format!(
            "[SetUp \"1\"]\n[FEN \"{FEN}\"]\n[Link \"{URL}\"]\n\n2. Rxe4+ Kd8 3. Rd4 Re8+ 4. Kf1 *"
        );
        let reimport: Value = post(
            "tactics",
            json!({
                "name":"Changed name", "pgn":trimmed, "first_move_is_setup":false,
                "puzzle_url":"https://www.chess.com/puzzles/problem/2"
            }),
        )
        .await?
        .error_for_status()?
        .json()
        .await?;
        assert_eq!(reimport, saved);
        let replay: Value = post("study/answer", answer)
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(replay, graded);

        for (tag, source) in [
            ("Link", "https://www.chess.com/game/live/2293026"),
            ("Link", "https://www.chess.com/"),
            (
                "Link",
                "https://www.chess.com.example.org/puzzles/problem/2293026",
            ),
            (
                "Link",
                "https://www.chess.com/puzzles/problem/2293026/analysis",
            ),
            ("Site", "Chess.com"),
        ] {
            let generic: Value = post(
                "tactics/import-options",
                json!({
                    "pgn":format!("[{tag} \"{source}\"]\n\n1. d4 *")
                }),
            )
            .await?
            .error_for_status()?
            .json()
            .await?;
            assert_eq!(generic, json!({"format":"generic_pgn","source_url":null}));
        }
        let field_url = "https://www.chess.com/puzzles/problem/1?share=1#top";
        let source_options: Value = post(
            "tactics/import-options",
            json!({
                "pgn":PGN,"puzzle_url":field_url
            }),
        )
        .await?
        .error_for_status()?
        .json()
        .await?;
        assert_eq!(
            source_options["source_url"],
            "https://www.chess.com/puzzles/problem/1"
        );
        let from_site: Value = post(
            "tactics/import-options",
            json!({
                "pgn":format!("[Site \"{URL}\"]\n\n1. d4 *")
            }),
        )
        .await?
        .error_for_status()?
        .json()
        .await?;
        assert_eq!(from_site["source_url"], URL);

        let generic: Value = post("tactics", json!({"name":"Generic","pgn":"1. d4 *"}))
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(generic["puzzle"]["route"]["moves"], json!(["d2d4"]));
        assert!(generic["puzzle"].get("source_url").is_none());
        let annotated: Value = post("tactics", json!({
            "name":"Renamed generic","pgn":"1. d4 *","puzzle_url":field_url,"first_move_is_setup":false
        })).await?.error_for_status()?.json().await?;
        assert_eq!(annotated["id"], generic["id"]);
        assert_eq!(annotated["puzzle"]["name"], "Generic");
        assert_eq!(
            annotated["puzzle"]["source_url"],
            "https://www.chess.com/puzzles/problem/1"
        );

        for invalid in [
            PGN.replace("1... h5", "1... h3"),
            format!("{}\n\n1... h5 *", PGN.split_once("\n\n").unwrap().0),
        ] {
            let response = post(
                "tactics",
                json!({"name":"Invalid","pgn":invalid,"format":"chess_com_puzzle"}),
            )
            .await?;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        let branch_pgn = format!(
            "{}\n\n1... h5 (1... h6 2. Bb4) 2. Rxe4+ (2. Bc5) *",
            PGN.split_once("\n\n").unwrap().0
        );
        let branch: Value = post(
            "tactics",
            json!({"name":"Branch fixture","pgn":branch_pgn,"format":"chess_com_puzzle"}),
        )
        .await?
        .error_for_status()?
        .json()
        .await?;
        let read = Database::read(&database)?;
        let answers: String = read.query_row(
            "SELECT answers FROM cards WHERE id=?1",
            [branch["id"].as_str().unwrap()],
            |row| row.get(0),
        )?;
        assert_eq!(
            serde_json::from_str::<Value>(&answers)?,
            json!(["a3c5", "f4e4"])
        );
        let old_pgn = format!("[Link \"{URL}\"]\n\n1. e4 (1. d4) *");
        let predecessor: Value = post(
            "tactics",
            json!({"name":"Predecessor puzzle","pgn":old_pgn}),
        )
        .await?
        .error_for_status()?
        .json()
        .await?;
        assert_eq!(predecessor["puzzle"]["route"]["moves"], json!(["e2e4"]));
        assert_eq!(
            predecessor["puzzle"]["route"]["fen"],
            chess::fen(&chess::position("")?)
        );
        assert_eq!(predecessor["puzzle"]["source_url"], URL);
        let answers: String = read.query_row(
            "SELECT answers FROM cards WHERE id=?1",
            [predecessor["id"].as_str().unwrap()],
            |row| row.get(0),
        )?;
        assert_eq!(
            serde_json::from_str::<Value>(&answers)?,
            json!(["d2d4", "e2e4"])
        );
        let listed: Vec<Value> = client
            .get(format!("{base}/tactics"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(listed.len(), 4);
        assert!(listed.contains(puzzle));
        assert!(listed.contains(&annotated["puzzle"]));
        let wrong = post(
            "tactics",
            json!({"name":"Wrong side","pgn":PGN,"first_move_is_setup":false}),
        )
        .await?;
        assert_eq!(wrong.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let mismatch: Value = wrong.json().await?;
        assert_eq!(mismatch["code"], "capture_setup_mismatch");
        assert_eq!(mismatch["verification"]["proposed"]["fen"], FEN);
        assert_eq!(mismatch["verification"]["current"]["move_uci"], "h7h5");

        let calls_before_invalid = engine_calls.load(SeqCst);
        let invalid_pgn = r#"[FEN "6k1/6P1/7p/8/5K2/3Q3P/1rp4n/8 b - - 0 1"]

1... c1=Q+ Kh9 *"#;
        let invalid = post(
            "tactics/capture",
            json!({
                "dataset":db::dataset(&read)?,
                "request":"00000000-0000-4000-8000-000000000010",
                "input":{"pgn":invalid_pgn,"first_move_is_setup":false}
            }),
        )
        .await?;
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
        assert_eq!(invalid.json::<Value>().await?["code"], "capture_invalid");
        assert_eq!(engine_calls.load(SeqCst), calls_before_invalid);
        let command = json!({
            "dataset": db::dataset(&read)?,
            "request": "00000000-0000-4000-8000-000000000011",
            "input": {
                "pgn": PGN.lines().filter(|line| !line.starts_with("[Link ")).collect::<Vec<_>>().join("\n"),
                "setup_default": "main_line_parity"
            }
        });
        let before_pair = read.query_row(
            "SELECT (SELECT count(*) FROM cards), (SELECT count(*) FROM tactic_import_provenance)",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )?;
        engine_behavior.store(6, SeqCst);
        let response = post(
            "tactics/capture",
            json!({
                "dataset": command["dataset"],
                "request": "00000000-0000-4000-8000-000000000013",
                "input": command["input"]
            }),
        )
        .await?;
        let status = response.status();
        let body: Value = response.json().await?;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["code"], "capture_inconclusive");
        assert_eq!(
            read.query_row(
                "SELECT (SELECT count(*) FROM cards), (SELECT count(*) FROM tactic_import_provenance)",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )?,
            before_pair
        );
        for (mode, status, code) in [
            (
                1,
                StatusCode::SERVICE_UNAVAILABLE,
                "capture_verification_unavailable",
            ),
            (
                2,
                StatusCode::SERVICE_UNAVAILABLE,
                "capture_verification_unavailable",
            ),
            (3, StatusCode::UNPROCESSABLE_ENTITY, "capture_inconclusive"),
            (4, StatusCode::UNPROCESSABLE_ENTITY, "capture_inconclusive"),
        ] {
            engine_behavior.store(mode, SeqCst);
            let response = post("tactics/capture", command.clone()).await?;
            assert_eq!(response.status(), status);
            assert_eq!(response.json::<Value>().await?["code"], code);
            assert_eq!(
                read.query_row("SELECT count(*) FROM tactic_capture_receipts", [], |r| r
                    .get::<_, i64>(0))?,
                0
            );
        }
        engine_behavior.store(0, SeqCst);
        let capture = post("tactics/capture", command.clone())
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        assert_eq!(capture["id"], id);
        assert_eq!(capture["puzzle"]["route"]["fen"], FEN);
        // A failed optional projection must never erase the authoritative Capture address.
        let fixture = rusqlite::Connection::open(&database)?;
        let token = capture["request"].as_str().unwrap();
        let stored: String = fixture.query_row(
            "SELECT reply FROM tactic_capture_receipts WHERE command=?1", [token], |row| row.get(0))?;
        let replace = "UPDATE tactic_capture_receipts SET reply=?2 WHERE command=?1";
        fixture.execute(replace, (token, "{}"))?;
        let recovered: Value = client.get(format!("{base}/tactics/capture-receipts/{token}"))
            .query(&[("dataset", &dataset)]).send().await?.error_for_status()?.json().await?;
        let confirmed: Value = post("tactics/capture", command.clone()).await?.error_for_status()?.json().await?;
        let held = json!({"request":token, "id":id, "withheld":true});
        assert_eq!((recovered, confirmed), (held.clone(), held));
        fixture.execute(replace, (token, stored))?;
        // The projection may reopen a different database after acceptance.
        let crossed = db::interactive::queries::capture_receipt(database.clone())
            .deliver("different-library".into(), tactic_capture::Receipt {
                request: token.into(), id: id.to_owned(),
            }, Instant::now() + Duration::from_secs(1))
            .await;
        assert_eq!(serde_json::from_slice::<Value>(&crossed)?,
            json!({"request":capture["request"],"id":capture["id"],"withheld":true}));
        let decision: String = read.query_row(
            "SELECT decision FROM tactic_import_provenance WHERE json_extract(decision, '$.capture_request')=?1",
            [command["request"].as_str().unwrap()],
            |row| row.get(0),
        )?;
        let decision: Value = serde_json::from_str(&decision)?;
        assert_eq!(decision["setup_default"], "main_line_parity");
        assert_eq!(decision["inferred_setup"], true);
        assert_eq!(decision["applied_setup"], 1);
        let solver_first = r#"[ChapterURL "https://lichess.org/study/iu5BCtnV/Es7tMPbS"]
[FEN "6k1/6P1/7p/8/5K2/3Q3P/1rp4n/8 b - - 0 1"]

1... c1=Q+ *"#;
        let solver_command = json!({
            "dataset": command["dataset"],
            "request":"00000000-0000-4000-8000-000000000013",
            "input":{"pgn":solver_first,"format":"chess_com_puzzle","setup_default":"main_line_parity"}
        });
        let solver_receipt = post("tactics/capture", solver_command.clone())
            .await?.error_for_status()?.json::<Value>().await?;
        assert_eq!(solver_receipt["puzzle"]["route"]["moves"], json!(["c2c1q"]));
        let clock_conflict = post(
            "tactics/capture",
            json!({
                "dataset": command["dataset"],
                "request":"00000000-0000-4000-8000-000000000014",
                "input":{"pgn":solver_first.replace("b - - 0 1","b - - 99 1")}
            }),
        )
        .await?;
        assert_eq!(clock_conflict.status(), StatusCode::CONFLICT);
        assert_eq!(
            clock_conflict.json::<Value>().await?["code"],
            "capture_identity_conflict"
        );
        let (_, audit_behavior, _, audit_engine) =
            fixture_engine(&database, tactic_worker_protocol::engine_path(&database)).await?;
        audit_behavior.store(5, SeqCst);
        let audit = tactic_import::audit_route(
            &chess::Route {
                fen: "6k1/6p1/5P1p/8/5K2/3Q3P/1rp4n/8 w - - 0 1".into(),
                moves: vec!["f6g7".into(), "c2c1q".into()],
            },
            &[],
            Some(&opening_engine::Endpoint::new(&database, owner)),
        )
        .await?;
        assert_eq!(audit["verdict"], "unavailable");
        assert!(audit["evidence"][0].is_object(), "{audit}");
        assert!(audit["evidence"][1].is_null(), "{audit}");
        audit_engine.abort();
        engine_behavior.store(5, SeqCst);

        let mut confirmed = command.clone();
        confirmed["request"] = json!("00000000-0000-4000-8000-000000000015");
        confirmed["input"]["first_move_is_setup"] = json!(true);
        let calls_before_confirmed = engine_calls.load(SeqCst);
        // Mode 5 rejects every paired request while this solver's roots are available.
        let response = post("tactics/capture", confirmed.clone()).await?;
        let status = response.status();
        let confirmed_reply: Value = response.json().await?;
        assert_eq!(status, StatusCode::OK, "{confirmed_reply}");
        assert_eq!(confirmed_reply["id"], id);
        assert_eq!(engine_calls.load(SeqCst), calls_before_confirmed + 1);
        let decision: String = read.query_row(
            "SELECT decision FROM tactic_import_provenance WHERE json_extract(decision, '$.capture_request')=?1",
            [confirmed["request"].as_str().unwrap()],
            |row| row.get(0),
        )?;
        let decision: Value = serde_json::from_str(&decision)?;
        assert_eq!(decision["explicit_setup"], true);
        assert!(decision["evidence"][0].is_null());
        assert!(decision["evidence"][1].is_object());

        app.test_writer()
            .submit(true, |db| {
                daily_store::prepare_test_day(db, chrono::Utc::now().timestamp())?;
                db.authorizer(Some(deny_import_provenance));
                Ok(())
            })?
            .wait()
            .await?;
        let calls_after_save = engine_calls.load(SeqCst);
        engine.abort(); // The companion is absent when the accepted delivery is replayed.
        let data_version = || read.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0));
        let version_before_replay = data_version()?;
        let confirmed_replay = post("tactics/capture", confirmed)
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        assert_eq!(confirmed_replay, confirmed_reply);
        assert_eq!(engine_calls.load(SeqCst), calls_after_save);
        assert_eq!(data_version()?, version_before_replay);

        let captured = post(
            "study/next",
            json!({"after":attempt["attempt"],"dataset":attempt["dataset"]}),
        )
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
        assert_eq!(captured["activity_mode"], "full_line", "{captured}");
        let recover_solver = || client
            .get(format!("{base}/tactics/capture-receipts/{}", solver_command["request"].as_str().unwrap()))
            .query(&[("dataset", command["dataset"].as_str().unwrap())])
            .send();
        let hidden = json!({
            "request":solver_command["request"], "id":solver_receipt["id"], "withheld":true
        });
        let before_hidden_reads = data_version()?;
        assert_eq!(recover_solver().await?.error_for_status()?.json::<Value>().await?, hidden);
        assert_eq!(post("tactics/capture", solver_command.clone()).await?
            .error_for_status()?.json::<Value>().await?, hidden);
        assert_eq!(post("tactics/capture", command.clone()).await?
            .error_for_status()?.json::<Value>().await?, capture);
        assert_eq!(data_version()?, before_hidden_reads);
        let move_reply = post("study/puzzle-move", json!({
            "dataset":captured["dataset"],"play":captured["puzzle"]["play"],"step":0,"played":"c2c1q"
        })).await?.error_for_status()?.json::<Value>().await?;
        assert_eq!(move_reply["result"]["rating"], "Good");
        assert_eq!(recover_solver().await?.error_for_status()?.json::<Value>().await?, solver_receipt);
        assert_eq!(post("tactics/capture", solver_command.clone()).await?
            .error_for_status()?.json::<Value>().await?, solver_receipt);
        assert_eq!(engine_calls.load(SeqCst), calls_after_save);
        let replay = post("tactics/capture", command.clone())
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        assert_eq!(replay, capture);
        let mut changed_policy = command.clone();
        changed_policy["input"]
            .as_object_mut()
            .unwrap()
            .remove("setup_default");
        let conflict = post("tactics/capture", changed_policy).await?;
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        assert_eq!(conflict.json::<Value>().await?["code"], "capture_conflict");
        assert_eq!(engine_calls.load(SeqCst), calls_after_save);
        let fresh = json!({
            "dataset": command["dataset"],
            "request": "00000000-0000-4000-8000-000000000012",
            "input": {"pgn": PGN}
        });
        let refused = post("tactics/capture", fresh).await?;
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            refused.json::<Value>().await?["code"],
            "capture_verification_unavailable"
        );
        assert_eq!(
            read.query_row("SELECT count(*) FROM tactic_capture_receipts", [], |r| r
                .get::<_, i64>(0))?,
            3
        );
        let oversized = json!({
            "dataset": command["dataset"], "request": command["request"],
            "input": {"pgn": format!("{PGN}\n{{{}}}", "x".repeat(2 * 1024 * 1024))}
        });
        assert_eq!(
            post("tactics/capture", oversized).await?.status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        let receipt = client
            .get(format!(
                "{base}/tactics/capture-receipts/{}",
                command["request"].as_str().unwrap()
            ))
            .query(&[("dataset", command["dataset"].as_str().unwrap())])
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        assert_eq!(receipt, capture);
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn drill_commands_share_ingress_deadline_and_fence_session_replacement() -> Result<()> {
        let _drill = drill::HTTP_TEST.lock().await;
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("fixture.sqlite3");
        let db = Database::init(&database)?;
        let save = |name: &str, color: &str, moves: &[&str]| {
            let input = serde_json::from_value(json!({
                "name": name, "color": color, "route": {"fen": "", "moves": moves},
            }))?;
            catalog::save_opening(&db, &input, None)
        };
        let mut white = [
            (save("Italian", "white", &["e2e4"])?, "e2e4"),
            (save("London", "white", &["d2d4"])?, "d2d4"),
        ];
        white.sort_unstable();
        let black = save("Sicilian", "black", &["e2e4", "c7c5"])?;
        db.execute("INSERT INTO learning SELECT id,1,1,1,2 FROM cards", [])?;
        let writer = writer::Writer::start(db, None)?;
        let serve = || async {
            let app = Arc::new(Runtime::new(database.clone(), writer.clone(), None));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let port = listener.local_addr()?.port();
            let server = tokio::spawn(
                axum::serve(listener, router(Path::new("."), port, app)).into_future(),
            );
            anyhow::Ok((port, server))
        };
        let (port, server) = serve().await?;
        let origin = format!("http://127.0.0.1:{port}/api");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()?;
        let post = |path, body: &Value| {
            client
                .post(format!("{origin}/drill/{path}"))
                .json(body)
                .send()
        };
        let list = |query: &[(&str, &str)]| {
            client
                .get(format!("{origin}/openings/repertoires"))
                .query(query)
                .send()
        };
        let all: Vec<Value> = list(&[]).await?.error_for_status()?.json().await?;
        assert_eq!(all.len(), 3);
        assert!(
            all.iter()
                .any(|row| row["id"] == black && row["color"] == "black")
        );
        let first_id = all[0]["id"].as_str().unwrap();
        let first_color = all[0]["color"].as_str().unwrap();
        let old_page: Vec<Value> = list(&[("after", first_id), ("color", first_color)])
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(old_page, all[1..]);
        let white_page: Vec<Value> = list(&[
            ("after", &white[0].0),
            ("color", ""),
            ("learner_color", "white"),
        ])
        .await?
        .error_for_status()?
        .json()
        .await?;
        assert_eq!(white_page.len(), 1);
        assert_eq!(white_page[0]["id"], white[1].0);
        assert_eq!(white_page[0]["color"], "white");
        let black_page: Vec<Value> = list(&[("learner_color", "black")])
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(black_page.len(), 1);
        assert_eq!(black_page[0]["id"], black);
        assert_eq!(
            list(&[("learner_color", "invalid")]).await?.status(),
            StatusCode::BAD_REQUEST,
        );

        // This is the body from the predecessor's one-repertoire launcher.
        // Choose the later ID so accidental widening would issue the other move.
        let start = json!({
            "session_id": "11223344556677881122334455667788",
            "repertoire_id": white[1].0,
            "color": "white",
        });

        // Hold one incomplete request. The slot spans body reception for all
        // commands, including stop, while the health route remains available.
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        stream.write_all(format!("POST /api/drill/stop HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{{").as_bytes()).await?;
        let lane = optional_read::Reader::Drill.slot();
        tokio::time::timeout(Duration::from_secs(1), async {
            while lane.available_permits() == 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .context("Drill must acquire its slot before reading the whole body")?;
        assert_eq!(
            post("start", &start).await?.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        client
            .get(format!("{origin}/health"))
            .send()
            .await?
            .error_for_status()?;
        let mut reply = String::new();
        tokio::time::timeout(Duration::from_secs(1), stream.read_to_string(&mut reply)).await??;
        assert!(reply.starts_with("HTTP/1.1 503 "), "{reply}");

        let first: Value = post("start", &start)
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(
            post("start", &start)
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?,
            first
        );
        let pending = json!({
            "session_id": first["session_id"], "incarnation": first["incarnation"],
            "revision": first["revision"], "uci": white[1].1,
        });
        let accepted: Value = post("move", &pending)
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(accepted["status"], "complete");
        assert_eq!(accepted["last_move"], white[1].1);
        assert_eq!(
            post("move", &pending)
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?,
            accepted,
        );
        let mut old = json!({"session_id":accepted["session_id"],"incarnation":accepted["incarnation"],"revision":accepted["revision"]});
        let advanced: Value = post("restart", &old)
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(post("stop", &old).await?.status(), StatusCode::CONFLICT);
        old["revision"] = advanced["revision"].clone();
        post("stop", &old).await?.error_for_status()?;
        post("stop", &old).await?.error_for_status()?;
        let replacement: Value = post("start", &start)
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_ne!(replacement["incarnation"], first["incarnation"]);
        old["revision"] = replacement["revision"].clone();
        for op in ["restart", "stop"] {
            let response = post(op, &old).await?;
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert_eq!(
                response.json::<Value>().await?["code"],
                "drill_session_expired"
            );
        }
        assert_eq!(
            post("start", &start).await?.json::<Value>().await?,
            replacement
        );
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());

        // A fresh runtime uses the same dataset and has no predecessor cursor.
        let (port, server) = serve().await?;
        let post = |path, body: &Value| {
            client
                .post(format!("http://127.0.0.1:{port}/api/drill/{path}"))
                .json(body)
                .send()
        };
        let expired = post("move", &pending).await?;
        assert_eq!(expired.status(), StatusCode::CONFLICT);
        assert_eq!(
            expired.json::<Value>().await?["code"],
            "drill_session_expired"
        );
        let fresh: Value = post("start", &start)
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_ne!(fresh["incarnation"], first["incarnation"]);
        assert_eq!(fresh["fen"], first["fen"]);
        assert_eq!(fresh["revision"], first["revision"]);
        let expired = post("move", &pending).await?;
        assert_eq!(expired.status(), StatusCode::CONFLICT);
        assert_eq!(
            expired.json::<Value>().await?["code"],
            "drill_session_expired"
        );
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn incomplete_pgn_receive_uses_only_its_route_slot() -> Result<()> {
        let _preview = TACTIC_PREVIEW_TEST.lock().await;
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("fixture.sqlite3");
        let db = Database::init(&database)?;
        let dataset = db::dataset(&db)?;
        let capture = json!({
            "dataset":db::dataset(&db)?,
            "request":"00000000-0000-4000-8000-000000000001",
            "input":{"pgn":"1. d4 d5 *","first_move_is_setup":false}
        });
        let staging = uploads::Staging::start(&database)?;
        let app = Arc::new(Runtime::new(
            database.clone(),
            writer::Writer::start(db, None)?,
            Some(staging.clone()),
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server = tokio::spawn(
            axum::serve(listener, router(Path::new("."), port, app.clone())).into_future(),
        );
        let origin = format!("http://127.0.0.1:{port}/api");
        let mut oversized = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        oversized.write_all(format!(
            "POST /api/tactics/capture HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            PGN_BODY_LIMIT + 1
        ).as_bytes()).await?;
        let mut response = String::new();
        tokio::time::timeout(
            Duration::from_secs(3),
            oversized.read_to_string(&mut response),
        )
        .await??;
        assert!(response.starts_with("HTTP/1.1 413 "), "{response}");
        assert!(
            response.contains("\"code\":\"pgn_payload_too_large\""),
            "{response}"
        );
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()?;
        let large_game = json!({
            "dataset":dataset, "request":"aaaaaaaa-0000-4000-8000-000000000002",
            "username":"Learner",
            "pgn": format!("[White \"Learner\"]\n[Black \"Other\"]\n\n1. e4 {{{}}} e5 1-0",
                "x".repeat(2 * 1024 * 1024))
        });
        staging.wait_until_ready_for_test().await?;
        let large_response = client
            .post(format!("{origin}/games/uploads"))
            .json(&large_game)
            .send()
            .await?;
        assert!(
            large_response.status().is_success(),
            "{}",
            large_response.text().await?
        );
        let tactic = json!({"name":"Puzzle","pgn":"1. d4 d5 1-0"});
        let upload = json!({
            "dataset":dataset, "request":"aaaaaaaa-0000-4000-8000-000000000003","username":"Learner",
            "pgn":"[White \"Learner\"]\n[Black \"Other\"]\n\n1. e4 e5 1-0"});
        let post = |path, body: &Value| client.post(format!("{origin}/{path}")).json(body).send();
        for (path, blocked, other, allowed, slot) in [
            (
                "games/uploads",
                &upload,
                "tactics/import-options",
                &tactic,
                &app.games_pgn_receive(),
            ),
            (
                "tactics",
                &tactic,
                "games/uploads",
                &upload,
                &app.tactics_pgn_receive(),
            ),
        ] {
            let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
            let prefix = format!(
                "POST /api/{path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: 1024\r\n\r\n{{"
            );
            stream.write_all(prefix.as_bytes()).await?;
            tokio::time::timeout(Duration::from_secs(1), async {
                while slot.available_permits() != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await?;
            let refused = post(path, blocked).await?;
            assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(refused.json::<Value>().await?["code"], "pgn_receive_busy");
            if path == "tactics" {
                let refused = post("tactics/capture", &capture).await?;
                assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
                assert_eq!(refused.json::<Value>().await?["code"], "pgn_receive_busy");
                let preview = post("tactics/import-options", &tactic).await?;
                assert_eq!(
                    preview.status(),
                    StatusCode::OK,
                    "{}",
                    preview.text().await?
                );
            }
            client
                .get(format!("{origin}/health"))
                .send()
                .await?
                .error_for_status()?;
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let response = post(other, allowed).await?;
                    if response.status() != StatusCode::SERVICE_UNAVAILABLE {
                        response.error_for_status()?;
                        return Ok::<_, reqwest::Error>(());
                    }
                    assert_eq!(
                        response.json::<Value>().await?["code"],
                        "staging_unavailable"
                    );
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await??;
            drop(stream);
            drop(tokio::time::timeout(Duration::from_secs(1), slot.acquire()).await??);
        }

        let mut preview = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        let body = serde_json::to_vec(&json!({"pgn":"1. d4 *","include_starts":true}))?;
        let headers = format!(
            "POST /api/tactics/import-options HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        preview.write_all(headers.as_bytes()).await?;
        preview.write_all(&body[..1]).await?;
        tokio::time::timeout(Duration::from_secs(1), async {
            while TACTIC_IMPORT_PREVIEW.available_permits() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        tokio::time::sleep(tactic_import::DELIVERY_TIME + Duration::from_millis(50)).await;

        let competing = post("tactics/import-options", &tactic).await?;
        assert_eq!(competing.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(competing.json::<Value>().await?["code"], "view_unavailable");
        for (path, command) in [("tactics/capture", &capture), ("tactics", &tactic)] {
            let delivery = post(path, command).await?;
            assert_eq!(delivery.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(
                delivery.json::<Value>().await?["code"],
                "capture_verification_unavailable"
            );
        }
        post("games/uploads", &upload).await?.error_for_status()?;
        assert_eq!(
            Database::read(&database)?.query_row(
                "SELECT count(*) FROM tactic_capture_receipts",
                [],
                |row| row.get::<_, i64>(0)
            )?,
            0
        );
        preview.write_all(&body[1..]).await?;
        let mut response = String::new();
        tokio::time::timeout(
            Duration::from_secs(3),
            preview.read_to_string(&mut response),
        )
        .await??;
        assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
        assert!(
            response.contains("\"format\":\"generic_pgn\""),
            "{response}"
        );
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn games_upload_rejection_addresses_only_unaccepted_payloads() -> Result<()> {
        async fn upload<S>(mut routes: S, input: &Value) -> Result<(StatusCode, Value)>
        where
            S: axum::ServiceExt<Request, Response = Response, Error = std::convert::Infallible>,
        {
            let request = axum::http::Request::builder()
                .method("POST")
                .uri("/api/games/uploads")
                .header("host", "127.0.0.1:0")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(input)?))?;
            let response = routes.call(request).await?;
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 4096).await?;
            Ok((status, serde_json::from_slice(&body)?))
        }

        let root = tempfile::tempdir()?;
        let path = root.path().join("games-upload.sqlite3");
        let db = Database::init(&path)?;
        let dataset = crate::db::dataset(&db)?;
        let writer = writer::Writer::start(db, None)?;
        let staging = uploads::Staging::start(&path)?;
        staging.wait_until_ready_for_test().await?;
        let (ready, worker) = tokio::sync::watch::channel(true);
        let app = Arc::new(Runtime::new(path.clone(), writer.clone(), Some(staging)).with_games_worker(worker));
        let routes = router(root.path(), 0, app);
        let request = "aaaaaaaa-0000-4000-8000-000000000006";
        let different = "aaaaaaaa-0000-4000-8000-000000000007";
        let invalid = json!({"dataset":dataset,"request":request,"username":"\u{feff}Learner","pgn":"1. e4 *"});
        let refused = |address: &str, error: &str| {
            json!({"code":"game_upload_payload_rejected","dataset":dataset,"request":address,"error":error})
        };
        assert_eq!(upload(routes.clone(), &invalid).await?, (
            StatusCode::UNPROCESSABLE_ENTITY, refused(request, "Enter a valid PGN player name."),
        ));
        let blank = json!({"dataset":dataset,"request":different,"username":"Learner","pgn":"\u{0085}"});
        assert_eq!(upload(routes.clone(), &blank).await?, (
            StatusCode::UNPROCESSABLE_ENTITY, refused(different, "Enter games PGN."),
        ));
        let mut stale = invalid.clone();
        stale["dataset"] = json!("stale");
        let stale_reply = (StatusCode::CONFLICT, json!({
            "code":"game_dataset_changed",
            "error":"The game archive changed. Reloading archive context."
        }));
        assert_eq!(upload(routes.clone(), &stale).await?, stale_reply);
        stale["username"] = json!("Learner");
        assert_eq!(upload(routes.clone(), &stale).await?, stale_reply);

        let read = Database::read(&path)?;
        let counts = || read.query_row(
            "SELECT (SELECT count(*) FROM jobs),(SELECT count(*) FROM game_payload),
                     (SELECT count(*) FROM game_upload_receipt)",
            [], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
        );
        assert_eq!(counts()?, (0, 0, 0));
        let mut valid = invalid.clone();
        valid["username"] = json!("Learner");
        let (status, receipt) = upload(routes.clone(), &valid).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(receipt["dataset"], dataset);
        assert_eq!(receipt["request"], request);
        assert_eq!(counts()?, (1, 1, 1));

        ready.send_replace(false);
        let (status, error) = upload(routes.clone(), &invalid).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(error.get("code").is_none(), "a retained address cannot release the browser journal: {error}");
        assert_eq!(upload(routes, &valid).await?, (StatusCode::OK, receipt));
        assert_eq!(counts()?, (1, 1, 1));
        writer.close();
        Ok(())
    }

    #[tokio::test]
    async fn invalid_games_upload_json_preserves_axum_rejections() -> Result<()> {
        let files = tempfile::tempdir()?;
        let database = files.path().join("upload-json-rejection.sqlite3");
        let db = Database::init(&database)?;
        let app = Arc::new(Runtime::new(database.clone(), writer::Writer::start(db, None)?, None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let routes = router(Path::new("."), address.port(), app);
        let server = tokio::spawn(async move { axum::serve(listener, routes).await });
        let client = reqwest::Client::builder().timeout(Duration::from_secs(2)).build()?;
        for (media, body, expected) in [
            ("application/json", r#"{"username":"Learner","pgn":12}"#, StatusCode::UNPROCESSABLE_ENTITY),
            ("application/json", "{", StatusCode::BAD_REQUEST),
            ("text/plain", "{}", StatusCode::UNSUPPORTED_MEDIA_TYPE),
        ] {
            let response = client.post(format!("http://{address}/api/games/uploads"))
                .header("content-type", media)
                .body(body)
                .send().await?;
            let status = response.status();
            let text = response.text().await?;
            assert_eq!(status, expected, "{media} {body}: {text}");
            let axum_body = if status == StatusCode::UNSUPPORTED_MEDIA_TYPE {
                axum::extract::rejection::MissingJsonContentType::default().body_text()
            } else {
                Json::<application::requests::GamesUpload>::from_bytes(body.as_bytes())
                    .err().expect("Invalid JSON fixture").body_text()
            };
            assert_eq!(text, axum_body);
        }
        let read = Database::read(&database)?;
        for table in ["jobs", "game_payload", "game_upload_receipt"] {
            assert_eq!(read.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row.get::<_, i64>(0))?, 0);
        }
        server.abort();

        // The mounted route may consume the application. Its operations must
        // work without importing this router, including on decoding errors.
        let application = include_str!("application.rs").split_whitespace().collect::<String>();
        assert!(!application.contains("super::"), "application imports its HTTP router");
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_retains_database_lock_until_detached_gap_preparation_exits() -> Result<()> {
        let files = tempfile::tempdir()?;
        let database = files.path().join("gap-preparation-shutdown.sqlite3");
        let db = Database::init(&database)?;
        let lock = lock_database(&database)?;
        let (shutdown, stop) = tokio::sync::watch::channel(false);
        let (writer, writer_thread) = writer::Writer::start_joinable(db, Some(lock), stop)?;
        let app = Arc::new(Runtime::new(database.clone(), writer.clone(), None));
        let (entered, preparing) = oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        gap_edit::hold_shutdown_preparation(database.clone(), move || {
            let _ = entered.send(());
            let _ = held.recv_timeout(Duration::from_secs(5));
        });

        let request = serde_json::from_value(json!({
            "report":"shutdown-gap", "gap":0, "pgn":"1. e4 e5 2. Nf3",
        }))?;
        let delivery = tokio::spawn(gap_edit::preview(
            database.clone(), shutdown.clone(), gap_edit::ReadAdmission::preview()?,
            request, study_disclosure::withheld_opening_positions,
        ));
        tokio::time::timeout(Duration::from_secs(2), preparing).await??;
        shutdown.send_replace(true);
        assert!(tokio::time::timeout(Duration::from_secs(2), delivery).await??.is_err());
        let mut closing = tokio::spawn(async move {
            close_writer_after_http_work(&app, writer, writer_thread).await
        });
        let retained = tokio::time::timeout(Duration::from_millis(60), &mut closing).await.is_err();
        let still_locked = lock_database(&database).is_err();
        assert!(gap_edit::ReadAdmission::preview().is_err());
        drop(gap_edit::ReadAdmission::correction()?);
        release.send(())?;
        if retained {
            tokio::time::timeout(Duration::from_secs(3), &mut closing).await???;
        }
        assert!(retained && still_locked, "Writer shut down before physical Gap preparation exited");
        drop(gap_edit::ReadAdmission::preview()?);
        let _next_owner = lock_database(&database)?;
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_retains_database_lock_until_detached_coverage_child_is_reaped() -> Result<()> {
        let files = tempfile::tempdir()?;
        let database = files.path().join("coverage-child-shutdown.sqlite3");
        let db = Database::init(&database)?;
        let lock = lock_database(&database)?;
        let repertoire = catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Shutdown Coverage".into(), color: "white".into(), start_at: 0,
            route: chess::Route { fen: String::new(), moves: vec!["e2e4".into()] },
        }, None)?;
        let (shutdown, stop) = tokio::sync::watch::channel(false);
        let (writer, writer_thread) = writer::Writer::start_joinable(db, Some(lock), stop.clone())?;
        let app = Arc::new(Runtime::new(database.clone(), writer.clone(), None));
        let (spawned, running) = oneshot::channel();
        let (reaping, cancelled) = oneshot::channel();
        let (release, held) = oneshot::channel();
        let (reaped, exited) = oneshot::channel();
        coverage::hold_shutdown_reaper(coverage::ProcessFixture {
            path: database.clone(), spawned, reaping, release: held, reaped,
        });
        let scan = serde_json::from_value(json!({
            "repertoire":repertoire, "color":"white", "through":1,
            "route":{"fen":"","moves":[]},
        }))?;
        let delivery = tokio::spawn(coverage::start(database.clone(), writer.clone(), stop, coverage::ScanAdmission::reserve()?, scan));
        let pid = tokio::time::timeout(Duration::from_secs(2), running).await??;
        assert!(pid > 0);
        delivery.abort();
        assert!(matches!(delivery.await, Err(error) if error.is_cancelled()));
        shutdown.send_replace(true);
        tokio::time::timeout(Duration::from_secs(2), cancelled).await??;
        let mut closing = tokio::spawn(async move {
            close_writer_after_http_work(&app, writer, writer_thread).await
        });
        let retained = tokio::time::timeout(Duration::from_millis(60), &mut closing).await.is_err();
        let still_locked = lock_database(&database).is_err();
        assert!(coverage::ScanAdmission::reserve().is_err());
        release.send(()).expect("Coverage reaper remained active");
        tokio::time::timeout(Duration::from_secs(3), exited).await??;
        if retained {
            tokio::time::timeout(Duration::from_secs(3), &mut closing).await???;
        }
        assert!(retained && still_locked, "Writer shut down before the Coverage child was reaped");
        drop(coverage::ScanAdmission::reserve()?);
        let _next_owner = lock_database(&database)?;
        assert_eq!(Database::read(&database)?.query_row(
            "SELECT count(*) FROM coverage_report", [], |row| row.get::<_, usize>(0),
        )?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_retains_database_lock_until_detached_explorer_credential_write_exits() -> Result<()> {
        let _credential_test = explorer_provider::CREDENTIAL_TEST.lock().await;
        let files = tempfile::tempdir()?;
        let database = files.path().canonicalize()?.join("explorer-shutdown.sqlite3");
        let db = Database::init(&database)?;
        let dataset = db::dataset(&db)?;
        let lock = lock_database(&database)?;
        let endpoint = explorer_provider::Endpoint::new(database.clone(), &dataset)?;
        let status = serde_json::to_value(endpoint.clone().connection(None).await?)?;
        let (shutdown, stop) = tokio::sync::watch::channel(false);
        let (writer, writer_thread) = writer::Writer::start_joinable(db, Some(lock), stop)?;
        let app = Arc::new(Runtime::new(database.clone(), writer.clone(), None).with_explorer(Some(endpoint)));
        let (entered, saving) = oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        explorer_provider::hold_credential_write(database.clone(), move || {
            let _ = entered.send(());
            let _ = held.recv_timeout(Duration::from_secs(5));
        });
        let command = serde_json::from_value(json!({
            "profile":status["profile"], "change":{"kind":"save","token":"fixture_explorer_token"},
        }))?;
        let provider = <application::ExplorerProvider as axum::extract::FromRef<App>>::from_ref(&app);
        let delivery = tokio::spawn(http_analysis::save_explorer_connection(State(provider), Json(command)));
        tokio::time::timeout(Duration::from_secs(2), saving).await??;
        delivery.abort();
        assert!(matches!(delivery.await, Err(error) if error.is_cancelled()));
        shutdown.send_replace(true);

        let mut closing = tokio::spawn(async move {
            close_writer_after_http_work(&app, writer, writer_thread).await
        });
        let retained = tokio::time::timeout(Duration::from_millis(60), &mut closing).await.is_err();
        let still_locked = lock_database(&database).is_err();
        release.send(())?;
        if retained {
            tokio::time::timeout(Duration::from_secs(3), &mut closing).await???;
        }
        assert!(retained && still_locked, "Writer shut down before the Explorer credential write exited");
        let _next_owner = lock_database(&database)?;
        let next = explorer_provider::Endpoint::new(database.clone(), &dataset)?;
        assert_eq!(serde_json::to_value(next.connection(None).await?)?["configured"], true);
        Ok(())
    }

    #[tokio::test]
    async fn writer_panic_keeps_service_lock_until_mounted_explorer_credential_write_exits() -> Result<()> {
        let _credential_test = explorer_provider::CREDENTIAL_TEST.lock().await;
        let files = tempfile::tempdir()?;
        let database = files.path().canonicalize()?.join("explorer-writer-panic.sqlite3");
        let dataset = db::dataset(&Database::init(&database)?)?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let origin = format!("http://{address}");
        let (ready, writer) = oneshot::channel();
        let server = tokio::spawn(serve_on(
            database.clone(), listener, None, true, std::future::pending(),
            |db, writer, stop, completion| {
                let _ = ready.send(writer.clone());
                start_study_preparation(db, writer, stop, completion)
            },
        ));
        let writer = tokio::time::timeout(Duration::from_secs(5), writer).await??;
        let status: Value = reqwest::Client::builder().timeout(Duration::from_secs(3)).build()?
            .get(format!("{origin}/api/settings/lichess-explorer")).send().await?
            .error_for_status()?.json().await?;
        let (entered, saving) = oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        explorer_provider::hold_credential_write(database.clone(), move || {
            let _ = entered.send(());
            let _ = held.recv_timeout(Duration::from_secs(5));
        });
        let command = serde_json::to_vec(&json!({
            "profile":status["profile"], "change":{"kind":"save","token":"fixture_explorer_token"},
        }))?;
        let mut socket = tokio::net::TcpStream::connect(address).await?;
        let headers = format!(
            "POST /api/settings/lichess-explorer HTTP/1.1\r\nHost: {address}\r\nOrigin: {origin}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            command.len(),
        );
        socket.write_all(headers.as_bytes()).await?;
        socket.write_all(&command).await?;
        tokio::time::timeout(Duration::from_secs(3), saving).await??;
        drop(socket);

        let mut completion = writer.completion();
        let admission = writer.submit(false, |_db| -> Result<()> {
            panic!("injected writer failure during Explorer credential write");
        })?;
        tokio::time::timeout(Duration::from_secs(3), completion.changed()).await??;
        assert_eq!(*completion.borrow(), Some(writer::WriterExit::Panicked));
        assert!(admission.wait().await.is_err());
        let still_locked = lock_database(&database).is_err();
        let still_serving_shutdown = !server.is_finished();
        release.send(())?;
        let error = tokio::time::timeout(Duration::from_secs(5), server).await??
            .expect_err("Writer failure was reported as a clean stop");
        assert!(format!("{error:#}").contains("tempo-writer panicked"));
        assert!(still_locked && still_serving_shutdown,
            "Database ownership ended after the writer panic before the credential write exited");
        let _next_owner = lock_database(&database)?;
        let next = explorer_provider::Endpoint::new(database, &dataset)?;
        assert_eq!(serde_json::to_value(next.connection(None).await?)?["configured"], true);
        Ok(())
    }

    #[tokio::test]
    async fn disconnected_upload_holds_its_decode_slot_until_the_worker_exits() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;

        let directory = tempfile::tempdir()?;
        let database = directory.path().join("upload-decode.sqlite3");
        let db = Database::init(&database)?;
        let dataset = db::dataset(&db)?;
        let (shutdown, stop) = tokio::sync::watch::channel(false);
        let (writer, writer_thread) = writer::Writer::start_joinable(db, None, stop.clone())?;
        let (decode_entered, decoding) = oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let decode_entered = std::sync::Mutex::new(Some(decode_entered));
        let held = std::sync::Mutex::new(held);
        let checkpoints = Arc::new(AtomicUsize::new(0));
        let worker_checkpoints = checkpoints.clone();
        let staged = uploads::Staging::start(&database)?;
        staged.wait_until_ready_for_test().await?;
        let app = Arc::new(
            Runtime::new(database.clone(), writer.clone(), Some(staged))
                .with_test_shutdown(shutdown.clone())
                .with_upload_decode_checkpoint(move || {
                    if worker_checkpoints.fetch_add(1, Ordering::Relaxed) == 0 {
                        let _ = decode_entered.lock().unwrap().take().unwrap().send(());
                        let _ = held.lock().unwrap().recv_timeout(Duration::from_secs(3));
                    }
                }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let routes = router(Path::new("."), address.port(), app.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, routes)
                .with_graceful_shutdown(wait_for_shutdown(stop))
                .await
        });
        let pgn = format!("1. e4 {{ {} }} e5 1-0", "x".repeat(256 * 1024));
        let body = serde_json::to_vec(&json!({
            "dataset":dataset, "request":"aaaaaaaa-0000-4000-8000-000000000005",
            "username":"Learner", "pgn":pgn,
        }))?;
        let mut socket = tokio::net::TcpStream::connect(address).await?;
        let headers = format!(
            "POST /api/games/uploads HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/vnd.tempo+json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        socket.write_all(headers.as_bytes()).await?;
        socket.write_all(&body).await?;
        tokio::time::timeout(Duration::from_secs(2), decoding).await??;
        let health = reqwest::Client::builder().timeout(Duration::from_secs(2)).build()?
            .get(format!("http://{address}/api/health")).send().await?;
        assert_eq!(health.status(), StatusCode::OK);

        drop(socket);
        shutdown.send_replace(true);
        let drained = app.drain_game_uploads();
        tokio::pin!(drained);
        let retained = tokio::time::timeout(Duration::from_millis(50), &mut drained)
            .await
            .is_err();
        release.send(())?;
        if retained {
            tokio::time::timeout(Duration::from_secs(3), &mut drained).await?;
        }
        tokio::time::timeout(Duration::from_secs(3), server).await???;
        writer.close();
        tokio::task::spawn_blocking(move || writer_thread.join().expect("writer panicked")).await??;
        assert!(retained, "upload drain released a decoder before physical completion");
        assert_eq!(checkpoints.load(Ordering::Relaxed), 1, "decoder started after cancellation");
        let read = Database::read(&database)?;
        for table in ["jobs", "game_payload", "game_upload_receipt"] {
            assert_eq!(read.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row.get::<_, i64>(0))?, 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn disconnected_upload_keeps_its_staging_slot_until_exit_without_accepting_a_job() -> Result<()> {
        use tokio::io::AsyncWriteExt;

        let directory = tempfile::tempdir()?;
        let database = directory.path().join("upload.sqlite3");
        let db = Database::init(&database)?;
        let dataset = db::dataset(&db)?;
        let (shutdown, stop) = tokio::sync::watch::channel(false);
        let (writer, writer_thread) = writer::Writer::start_joinable(db, None, stop.clone())?;
        let (stage_entered, staging) = oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let stage_entered = std::sync::Mutex::new(Some(stage_entered));
        let held = std::sync::Mutex::new(held);
        let staged = uploads::Staging::start(&database)?.with_manual_barrier(move || {
            if let Some(entered) = stage_entered.lock().unwrap().take() {
                let _ = entered.send(());
                let _ = held.lock().unwrap().recv_timeout(Duration::from_secs(3));
            }
        });
        staged.wait_until_ready_for_test().await?;
        let app = Arc::new(
            Runtime::new(database.clone(), writer.clone(), Some(staged))
                .with_test_shutdown(shutdown.clone()),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let routes = router(Path::new("."), address.port(), app.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, routes)
                .with_graceful_shutdown(wait_for_shutdown(stop))
                .await
        });
        let pgn = serde_json::to_vec(&json!({
            "dataset":dataset, "request":"aaaaaaaa-0000-4000-8000-000000000004",
            "username":"Learner",
            "pgn":"[White \"Learner\"]\n[Black \"Opponent\"]\n\n1. e4 e5 1-0"
        }))?;
        let mut socket = tokio::net::TcpStream::connect(address).await?;
        let headers = format!(
            "POST /api/games/uploads HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            pgn.len()
        );
        socket.write_all(headers.as_bytes()).await?;
        socket.write_all(&pgn).await?;
        tokio::time::timeout(Duration::from_secs(2), staging).await??;
        let health = reqwest::Client::builder().timeout(Duration::from_secs(2)).build()?
            .get(format!("http://{address}/api/health")).send().await?;
        assert_eq!(health.status(), StatusCode::OK);
        drop(socket);
        shutdown.send_replace(true);
        let drained = app.drain_game_uploads();
        tokio::pin!(drained);
        let retained = tokio::time::timeout(Duration::from_millis(50), &mut drained)
            .await
            .is_err();
        let jobs = || -> Result<i64> {
            Ok(Database::read(&database)?.query_row("SELECT count(*) FROM jobs", [], |row| row.get(0))?)
        };
        let during = jobs()?;
        release.send(())?;
        tokio::time::timeout(Duration::from_secs(3), &mut drained).await?;
        tokio::time::timeout(Duration::from_secs(3), server).await???;
        writer.close();
        tokio::task::spawn_blocking(move || writer_thread.join().expect("writer panicked")).await??;
        assert!(retained, "drain released the stage while its blocking worker was active");
        assert_eq!(during, 0);
        assert_eq!(jobs()?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn game_upload_replays_one_job_after_disconnect_and_rejects_changed_payload() -> Result<()> {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::AsyncWriteExt;

        let directory = tempfile::tempdir()?;
        let database = directory.path().join("upload.sqlite3");
        let poison = database.with_extension("uploads");
        std::fs::write(&poison, b"obsolete staging path is unavailable")?;
        let db = Database::init(&database)?;
        let dataset = db::dataset(&db)?;
        let (commit, claimed) = oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let accepting = Arc::new(AtomicBool::new(false));
        let writes_receipt = accepting.clone();
        db.update_hook(Some(move |_, _: &str, table: &str, _| {
            if table == "game_upload_receipt" {
                writes_receipt.store(true, Ordering::Relaxed);
            }
        }));
        let mut commit = Some(commit);
        db.commit_hook(Some(move || {
            if !accepting.swap(false, Ordering::Relaxed) {
                return false;
            }
            let Some(commit) = commit.take() else { return false };
            let _ = commit.send(());
            held.recv_timeout(Duration::from_secs(5)).is_err()
        }));
        let writer = writer::Writer::start(db, None)?;
        let staging = uploads::Staging::start(&database)?;
        staging.wait_until_ready_for_test().await?;
        let (worker_ready, worker) = tokio::sync::watch::channel(true);
        let app = Arc::new(Runtime::new(database.clone(), writer.clone(), Some(staging))
            .with_games_worker(worker));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let url = format!("http://{address}/api/games/uploads");
        let server = tokio::spawn(axum::serve(listener, router(directory.path(), address.port(), app.clone())).into_future());
        let client = reqwest::Client::builder().timeout(Duration::from_secs(3)).build()?;
        let no_identity = client.post(&url).json(&json!({"username":"Learner","pgn":"1. e4 *"})).send().await?;
        assert_eq!(no_identity.status(), StatusCode::BAD_REQUEST);
        assert_eq!(no_identity.json::<Value>().await?["code"], "game_upload_identity_required");

        let mut input = json!({"dataset":dataset, "request":"aaaaaaaa-0000-4000-8000-000000000006",
            "username":"Learner", "pgn":"1. e4 *"});
        let body = serde_json::to_vec(&input)?;
        let headers = format!("POST /api/games/uploads HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
        let mut socket = tokio::net::TcpStream::connect(address).await?;
        socket.write_all(headers.as_bytes()).await?;
        socket.write_all(&body).await?;
        tokio::time::timeout(Duration::from_secs(3), claimed).await??;
        drop(socket);
        release.send(())?;
        // This barrier is ordered after the accepted upload transaction.
        writer.foreground(|_| Ok(())).await?;
        worker_ready.send_replace(false);
        let full = app.test_upload_slots().try_acquire_many_owned(2)?;
        let receipt: Value = client.post(&url).json(&input).send().await?.error_for_status()?.json().await?;
        assert_eq!(receipt["dataset"], input["dataset"]);
        assert_eq!(receipt["request"], input["request"]);
        input["pgn"] = json!("1. d4 *");
        let conflict = client.post(&url).json(&input).send().await?;
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        assert_eq!(conflict.json::<Value>().await?["code"], "game_upload_conflict");
        let db = Database::read(&database)?;
        let saved: (i64, i64, i64, i64) = db.query_row(
            "SELECT count(*),count(game_payload_id),min(id),(SELECT count(*) FROM game_upload_receipt) FROM jobs",
            [], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)),
        )?;
        assert_eq!(saved, (1, 1, receipt["id"].as_i64().unwrap(), 1));
        assert_eq!(std::fs::read(poison)?, b"obsolete staging path is unavailable");
        drop(full);
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn coverage_reads_do_not_spend_command_preparation() -> Result<()> {
        let files = tempfile::tempdir()?;
        let database = files.path().join("independent-gap-reads.sqlite3");
        let db = Database::init(&database)?;
        let app = Arc::new(Runtime::new(database.clone(), writer::Writer::start(db, None)?, None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let routes = router(Path::new("."), port, app.clone());
        let server = tokio::spawn(async move { axum::serve(listener, routes).await });
        let client = reqwest::Client::builder().timeout(Duration::from_secs(8)).build()?;
        let post = |route: &str, body: Value| {
            client.post(format!("http://127.0.0.1:{port}/api/{route}")).json(&body)
        };
        let draft = json!({"report":"absent","gap":0,"pgn":"1. e4 e5"});
        let mut deliveries = Vec::new();
        for (route, body) in [
            ("coverage/preview", draft.clone()),
            ("coverage/correct", json!({"draft":draft,"position":"before"})),
        ] {
            let (entered, running) = oneshot::channel();
            let (release, held) = std::sync::mpsc::channel();
            gap_edit::hold_shutdown_preparation(database.clone(), move || {
                let _ = entered.send(());
                let _ = held.recv_timeout(Duration::from_secs(6));
            });
            let delivery = tokio::spawn(post(route, body).send());
            tokio::time::timeout(Duration::from_secs(2), running).await??;
            deliveries.push((release, delivery));
            assert_eq!(post(route, json!({})).send().await?.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
        let dataset = db::dataset(&Database::read(&database)?)?;
        let opening = json!({"name":"Independent","color":"white","dataset":dataset,
            "request":"c06e0123-3141-4849-b001-c001cafe0001",
            "route":{"fen":chess::fen(&chess::position("")?),"moves":["e2e4"]}});
        let accepted = post("openings", opening.clone()).send().await?;
        assert!(accepted.status().is_success(),
            "optional Coverage reads denied opening Save: {}", accepted.status());
        let receipt = accepted.json::<Value>().await?;
        let replay = post("openings", opening).send().await?.error_for_status()?.json::<Value>().await?;
        assert_eq!(receipt, replay, "the original Save must remain recoverable");
        assert_eq!(app.test_content_slots().available_permits(), 2);
        for (release, request) in deliveries {
            release.send(())?;
            let refused = request.await??;
            assert!(!refused.status().is_success());
            assert_ne!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
        let count = Database::read(&database)?.query_row(
            "SELECT count(*) FROM authored_openings WHERE name='Independent'", [], |row| row.get::<_, i64>(0),
        )?;
        assert_eq!(count, 1);
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn preparation_slots_keep_preview_staging_and_commands_independent() -> Result<()> {
        let _preview = TACTIC_PREVIEW_TEST.lock().await;
        let directory =
            std::env::temp_dir().join(format!("tempo-preview-{:x}", rand::random::<u128>()));
        std::fs::create_dir(&directory)?;
        let database = directory.join("fixture.sqlite3");
        let mut db = Database::init(&database)?;
        let dataset = db::dataset(&db)?;
        queue_store::seed_batch(&mut db)?;
        let app = Arc::new(Runtime::new(
            database.clone(),
            writer::Writer::start(db, None)?,
            Some(uploads::Staging::start(&database)?),
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let routes = router(Path::new("."), port, app.clone());
        let server = tokio::spawn(async move { axum::serve(listener, routes).await });
        let (started, running) = oneshot::channel();
        let (release, held) = oneshot::channel();
        let (reported_cancel, cancelled) = oneshot::channel();
        let caller = tokio::spawn(run_preview(
            OPENING_PREVIEW.try_acquire()?,
            Instant::now() + PGN_DEADLINE,
            None,
            move |flag| {
                let _ = started.send(());
                let _ = held.blocking_recv();
                let _ = reported_cancel.send(flag.load(std::sync::atomic::Ordering::Relaxed));
                Ok(())
            },
        ));
        running.await?;
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());

        let client = reqwest::Client::new();
        let post = |route: &str, data: Value| {
            client
                .post(format!("http://127.0.0.1:{port}/api/{route}"))
                .timeout(Duration::from_secs(3))
                .json(&data)
                .send()
        };
        let preview = json!({"pgn": "1. c4 e5 1-0"});
        let response = post("openings/pgn", preview.clone()).await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.json::<Value>().await?["code"], "view_unavailable");

        let staging_slots = app.test_upload_slots().try_acquire_many_owned(2)?;
        let upload_payload = json!({
            "dataset":dataset, "request":"aaaaaaaa-0000-4000-8000-000000000005","username":"Learner",
            "pgn":"[White \"Learner\"]\n[Black \"Other\"]\n\n1. e4 e5 1-0"});
        let blocked = post("games/uploads", upload_payload.clone()).await?;
        assert_eq!(blocked.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            blocked.json::<Value>().await?["code"],
            "staging_unavailable"
        );
        let jobs: usize =
            Database::read(&database)?
                .query_row("SELECT count(*) FROM jobs", [], |row| row.get(0))?;
        assert_eq!(jobs, 0);
        let branch_slot = optional_read::Reader::OpeningBranchPreview.slot().try_acquire()?;
        let preview_path = "openings/edit/branch-preview";
        let blocked = post(preview_path, json!({})).await?;
        assert_eq!(blocked.status(), StatusCode::SERVICE_UNAVAILABLE,
            "branch capacity must be claimed before JSON extraction");
        for (route, payload) in [
            ("tactics/import-options", json!({"pgn":"1. d4 d5 1-0"})),
            (
                "openings",
                json!({"name":"Line","color":"white",
                "route":{"fen":chess::fen(&chess::position("")?),"moves":["e2e4"]}}),
            ),
        ] {
            post(route, payload).await?.error_for_status()?;
        }
        drop(staging_slots);
        let content_slots = app.test_content_slots().try_acquire_many_owned(2)?;
        drop(branch_slot);
        let branch = {
            let db = Database::read(&database)?;
            let repertoire: String = db.query_row(
                "SELECT repertoire_id FROM authored_openings WHERE name='Line'", [], |row| row.get(0),
            )?;
            let revision = opening_replacement::revision(&db, &repertoire)?;
            json!({"dataset":dataset,"repertoire":repertoire,"color":"white","revision":revision,"moves":["e2e4"]})
        };
        let response = post(preview_path, branch.clone()).await?;
        assert_eq!(response.status(), StatusCode::OK, "branch preview must not require a content permit");
        let impact = response.json::<Value>().await?;
        assert_eq!(impact["kind"], "branch_preview");
        assert_eq!(impact["lines"], 1);
        let oversized = post(preview_path, json!({"dataset":"x".repeat(16 * 1024)})).await?;
        assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let mut retired = branch;
        retired["kind"] = json!("preview_branch");
        assert_eq!(post("openings/edit", retired).await?.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let mut upload = post("games/uploads", upload_payload.clone()).await?;
        if upload.status() == StatusCode::SERVICE_UNAVAILABLE {
            assert_eq!(upload.json::<Value>().await?["code"], "staging_unavailable");
            tokio::time::sleep(Duration::from_millis(100)).await;
            upload = post("games/uploads", upload_payload).await?;
        }
        upload.error_for_status()?;
        app.test_writer()
            .submit(true, |c| {
                daily_store::prepare_test_day(c, chrono::Utc::now().timestamp())
            })?
            .wait()
            .await?;
        let attempt: Value = post("study/next", json!({"after":null}))
            .await?
            .error_for_status()?
            .json()
            .await?;
        let (endpoint, intent) = if attempt["activity_mode"] == "opening_line" {
            (
                "study/opening-line",
                json!({"run":attempt["attempt"],"dataset":attempt["dataset"],
                "revision":attempt["opening"]["revision"],"action":{"kind":"reveal"}}),
            )
        } else {
            (
                "study/answer",
                json!({"attempt":attempt["attempt"],"dataset":attempt["dataset"],"played":null}),
            )
        };
        let result: Value = post(endpoint, intent)
            .await?
            .error_for_status()?
            .json()
            .await?;
        let rating = if endpoint == "study/opening-line" {
            &result["view"]["opening"]["feedback"]["rating"]
        } else {
            &result["rating"]
        };
        assert_eq!(rating, "Again");
        drop(content_slots);

        release.send(()).unwrap();
        assert!(cancelled.await?, "physical preview did not observe the disconnected caller");
        drop(tokio::time::timeout(Duration::from_secs(1), OPENING_PREVIEW.acquire()).await??);
        let route: Value = post("openings/pgn", preview)
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(route["moves"], json!(["c2c4", "e7e5"]));
        server.abort();
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tactic_preparation_shutdown_reaches_the_parser_before_releasing_its_slot() -> Result<()> {
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let (entered, running) = oneshot::channel();
        let (release, held) = oneshot::channel();
        let (checked, parser) = oneshot::channel();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let worker = tokio::spawn(application::prepare_tactic(deadline, Some(shutdown), move |_, flag| {
            entered.send(()).unwrap();
            held.blocking_recv()?;
            let input = serde_json::from_value(json!({"name":"Puzzle","pgn":"1. e4 e5 *"}))?;
            let result = tactic_import::parse_before(input, true, Some(deadline.into_std()), Some(flag));
            let timed_out = result.err().and_then(|error| {
                error.downcast_ref::<io::Error>().map(io::Error::kind)
            }) == Some(io::ErrorKind::TimedOut);
            let _ = checked.send(timed_out);
            Ok(())
        }));
        running.await?;
        stop.send_replace(true);
        let reply = tokio::time::timeout(Duration::from_secs(1), worker).await??;
        assert!(reply.is_err(), "shutdown returned a disposable preparation result");
        let blocked = application::prepare_tactic(deadline, None, |_, _| Ok(())).await;
        assert!(blocked.is_err(), "physical tactic worker released its slot prematurely");
        release.send(()).unwrap();
        assert!(parser.await?, "the PGN parser did not observe shutdown");
        Ok(())
    }

    #[test]
    fn expired_preview_input_stops_the_pgn_reader() {
        let error = chess::preview_pgn(PreviewInput {
            bytes: b"1. c4 e5 1-0",
            deadline: Instant::now(),
            cancelled: None,
        })
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::TimedOut
        );
    }
}

async fn mistake(State(api): State<application::Mistake>, Query(query): Query<opening_line::StepQuery>) -> ViewResult {
    api.read(query).await
}

async fn browse_mistake(State(api): State<application::BrowseMistake>, Query(query): Query<mistake_notes::BrowseMistake>) -> ViewResult {
    api.read(query).await
}

async fn receive_note_import(
    State(slot): State<Arc<Semaphore>>, request: Request, next: Next,
) -> Response {
    receive_pgn_with_limit(slot, request, next, 1024 * 1024, PGN_DEADLINE).await
}

async fn export_mistake_notes(
    State(api): State<application::ExportMistakeNotes>,
    Query(input): Query<repertoire_notes::Scope>,
) -> ViewResult {
    api.read(input).await
}

async fn import_mistake_notes(
    State(api): State<application::ImportMistakeNotes>,
    Extension(PgnReceiveDeadline(deadline)): Extension<PgnReceiveDeadline>,
    Json(input): Json<repertoire_notes::Import>,
) -> ApiResult {
    api.apply(input, deadline).await
}

async fn preview_mistake_notes(
    State(api): State<application::PreviewMistakeNotes>,
    request: Request,
) -> Result<Response, Response> {
    let reader = optional_read::Reader::StudyCardNotes;
    let (admission, input) = http_analysis::admitted_read_input(request, reader, reader.deadline()).await?;
    Ok(api.read(admission, input).await.into_response())
}
