//! HTTP extraction for optional analysis and its explicit authoring commands.
use super::{ApiError, ApiResult, ViewResult};
use crate::coverage::ReportOperations;
use crate::coverage::ScanOperations;
use crate::coverage::review::GapReviewOperations;
use crate::gap_edit::EditOperations;
use crate::opening_engine::EngineBrowse;
use crate::repertoire_similarity::SimilarityBrowse;
use crate::study_move_review::ReviewOperations;
use anyhow::Result;
use axum::{
    Json,
    extract::{Path, State},
};

pub(super) async fn coverage_report(
    State(app): State<ReportOperations>,
    Path(id): Path<String>,
    axum::extract::Query(page): axum::extract::Query<crate::coverage::Page>,
) -> ViewResult {
    crate::coverage::read(app, id, page).await
}

pub(super) async fn coverage_gaps(
    State(app): State<ReportOperations>,
    Path(id): Path<String>,
    axum::extract::Query(page): axum::extract::Query<crate::coverage::Page>,
) -> ViewResult {
    crate::coverage::gaps(app, id, page).await
}

pub(super) async fn coverage_studied(
    State(app): State<ReportOperations>,
    Path(id): Path<String>,
) -> ViewResult {
    crate::coverage::studied(app, id).await
}

pub(super) async fn apply_coverage(
    State(app): State<ReportOperations>,
    Path(id): Path<String>,
    Json(input): Json<crate::coverage::Apply>,
) -> ApiResult {
    crate::coverage::apply(app, id, input).await
}

pub(super) async fn start_coverage(
    State(app): State<ScanOperations>,
    Json(scan): Json<crate::coverage::Scan>,
) -> ApiResult {
    crate::coverage::start(app, scan).await
}

pub(super) async fn review_gap(
    State(app): State<GapReviewOperations>,
    Json(address): Json<crate::coverage::review::Address>,
) -> Result<Json<crate::coverage::review::Reply>, ApiError> {
    crate::coverage::review::review(app, address).await
}

pub(super) async fn preview_gap_edit(
    State(app): State<EditOperations>,
    Json(input): Json<crate::gap_edit::Preview>,
) -> ApiResult {
    crate::gap_edit::preview(app, input).await
}

pub(super) async fn replace_gap(
    State(app): State<EditOperations>,
    Json(input): Json<crate::gap_edit::Replace>,
) -> ApiResult {
    crate::gap_edit::replace(app, input).await
}

pub(super) async fn correct_gap(
    State(app): State<EditOperations>,
    Json(input): Json<crate::gap_edit::Correct>,
) -> ApiResult {
    crate::gap_edit::correct(app, input).await
}

pub(super) async fn save_gap(
    State(app): State<EditOperations>,
    Json(input): Json<crate::gap_edit::Save>,
) -> ApiResult {
    crate::gap_edit::save(app, input).await
}

pub(super) async fn gap_save_progress(
    State(app): State<EditOperations>,
    axum::extract::Path(command): axum::extract::Path<String>,
) -> crate::ViewResult {
    crate::gap_edit::progress(app, command).await
}

pub(super) async fn study_move_review(
    State(app): State<ReviewOperations>,
    Json(address): Json<crate::study_move_review::Address>,
) -> ApiResult {
    crate::study_move_review::read(app, address).await
}

pub(super) async fn study_move_evidence(
    State(app): State<ReviewOperations>,
    Json(input): Json<crate::study_move_review::Evidence>,
) -> ApiResult {
    crate::study_move_review::evidence(app, input).await
}

pub(super) async fn preview_study_move_edit(
    State(app): State<ReviewOperations>,
    Json(edit): Json<crate::study_move_review::Edit>,
) -> ApiResult {
    crate::study_move_review::preview(app, edit).await
}

pub(super) async fn apply_study_move_edit(
    State(app): State<ReviewOperations>,
    Json(input): Json<crate::study_move_review::Confirm>,
) -> ApiResult {
    crate::study_move_review::apply(app, input).await
}

pub(super) async fn browse_engine_moves(
    State(app): State<EngineBrowse>,
    Json(request): Json<crate::opening_engine::BrowseRequest>,
) -> ViewResult {
    crate::opening_engine::browse(app, request).await
}

pub(super) async fn browse_similar_moves(
    axum::extract::State(app): axum::extract::State<SimilarityBrowse>,
    axum::Json(request): axum::Json<crate::repertoire_similarity::BrowseRequest>,
) -> crate::ViewResult {
    crate::repertoire_similarity::browse(app, request).await
}
