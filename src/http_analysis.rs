//! HTTP extraction for optional analysis and its explicit authoring commands.
use super::{ApiError, ApiResult, ViewResult, application};
use anyhow::Result;
use axum::{
    Json,
    extract::{Path, State},
};

pub(super) async fn coverage_report(
    State(app): State<application::CoverageReport>,
    Path(id): Path<String>,
    axum::extract::Query(page): axum::extract::Query<crate::coverage::Page>,
) -> ViewResult {
    app.call(id, page).await
}

pub(super) async fn coverage_gaps(
    State(app): State<application::CoverageGaps>,
    Path(id): Path<String>,
    axum::extract::Query(page): axum::extract::Query<crate::coverage::Page>,
) -> ViewResult {
    app.call(id, page).await
}

pub(super) async fn coverage_studied(
    State(app): State<application::CoverageStudied>,
    Path(id): Path<String>,
) -> ViewResult {
    app.call(id).await
}

pub(super) async fn apply_coverage(
    State(app): State<application::ApplyCoverage>,
    Path(id): Path<String>,
    Json(input): Json<crate::coverage::Apply>,
) -> ApiResult {
    app.call(id, input).await
}

pub(super) async fn start_coverage(
    State(app): State<application::StartCoverage>,
    Json(scan): Json<crate::coverage::Scan>,
) -> ApiResult {
    app.call(scan).await
}

pub(super) async fn review_gap(
    State(app): State<application::ReviewGap>,
    Json(address): Json<crate::coverage::review::Address>,
) -> Result<Json<crate::coverage::review::Reply>, ApiError> {
    app.call(address).await
}

pub(super) async fn preview_gap_edit(
    State(app): State<application::PreviewGapEdit>,
    Json(input): Json<crate::gap_edit::Preview>,
) -> ApiResult {
    app.call(input).await
}

pub(super) async fn replace_gap(
    State(app): State<application::ReplaceGap>,
    Json(input): Json<crate::gap_edit::Replace>,
) -> ApiResult {
    app.call(input).await
}

pub(super) async fn correct_gap(
    State(app): State<application::CorrectGap>,
    Json(input): Json<crate::gap_edit::Correct>,
) -> ApiResult {
    app.call(input).await
}

pub(super) async fn save_gap(
    State(app): State<application::SaveGap>,
    Json(input): Json<crate::gap_edit::Save>,
) -> ApiResult {
    app.call(input).await
}

pub(super) async fn gap_save_progress(
    State(app): State<application::GapSaveProgress>,
    axum::extract::Path(command): axum::extract::Path<String>,
) -> crate::ViewResult {
    app.call(command).await
}

pub(super) async fn browse_engine_moves(
    State(app): State<application::BrowseEngineMoves>,
    Json(request): Json<crate::opening_engine::BrowseRequest>,
) -> ViewResult {
    app.call(request).await
}

pub(super) async fn browse_similar_moves(
    axum::extract::State(app): axum::extract::State<application::BrowseSimilarMoves>,
    axum::Json(request): axum::Json<crate::repertoire_similarity::BrowseRequest>,
) -> crate::ViewResult {
    app.call(request).await
}
