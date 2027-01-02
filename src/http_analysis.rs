//! HTTP extraction for optional analysis and its explicit authoring commands.
use crate::http_result::{ApiError, ApiResult, ViewResult};
use crate::{application, threat_analysis};
use anyhow::Result;
use axum::{
    Json,
    extract::{FromRequest, Path, Request, State},
    http::header::CACHE_CONTROL,
    response::{IntoResponse, Response},
};

pub(super) async fn coverage_gaps(
    State(app): State<application::CoverageGaps>,
    Path(id): Path<String>,
    axum::extract::Query(page): axum::extract::Query<crate::coverage::Page>,
) -> ViewResult {
    app.call(id, page).await
}

pub(super) async fn inspect_coverage_gap(
    State(app): State<application::InspectCoverageGap>,
    Path(id): Path<String>,
    axum::extract::Query(address): axum::extract::Query<crate::coverage::InspectGap>,
) -> ViewResult {
    app.call(id, address).await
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

pub(super) async fn priority_gaps(
    State(app): State<application::PriorityGaps>,
    axum::extract::Query(page): axum::extract::Query<crate::coverage::priority::Page>,
) -> ViewResult {
    app.call(page).await
}

#[derive(serde::Deserialize)]
pub(super) struct PriorityRefresh {
    dataset: String,
}

pub(super) async fn inspect_priority_gap(
    State(app): State<application::InspectPriorityGap>,
    axum::extract::Query(address): axum::extract::Query<crate::coverage::priority::Address>,
) -> ViewResult {
    app.call(address).await
}

pub(super) async fn refresh_priority_gaps(
    State(app): State<application::RefreshPriorityGaps>,
    request: Request,
) -> Result<Response, Response> {
    let received = std::time::Instant::now();
    let reader = crate::optional_read::Reader::CoverageGaps;
    let (admission, input) = admitted_read_input::<PriorityRefresh>(request, reader, reader.deadline()).await?;
    Ok(app.call(admission, input.dataset, received).await.into_response())
}

pub(super) async fn coverage_exclusions(
    State(app): State<application::CoverageExclusions>,
    axum::extract::Query(query): axum::extract::Query<crate::coverage::exclusion::Query>,
) -> ViewResult {
    app.call(query).await
}

pub(super) async fn change_coverage_exclusion(
    State(app): State<application::ChangeCoverageExclusion>,
    Json(input): Json<crate::coverage::exclusion::Command>,
) -> ApiResult {
    app.call(input).await
}

pub(super) async fn start_coverage(
    State(app): State<application::StartCoverage>,
    request: Request,
) -> Result<Response, Response> {
    let admission = crate::coverage::ScanAdmission::reserve()
        .map_err(|error| ApiError(error).into_response())?;
    let scan = read_json_before(request, admission.receive_by().into()).await?;
    Ok(app.call(admission, scan).await.into_response())
}

pub(super) async fn preview_gap_edit(
    State(app): State<application::PreviewGapEdit>,
    request: Request,
) -> Result<Response, Response> {
    let admission = crate::gap_edit::ReadAdmission::preview()
        .map_err(|error| ApiError(error).into_response())?;
    let input = read_json_before(request, admission.receive_by().into()).await?;
    Ok(app.call(admission, input).await.into_response())
}

pub(super) async fn replace_gap(
    State(app): State<application::ReplaceGap>,
    Json(input): Json<crate::gap_edit::Replace>,
) -> ApiResult {
    app.call(input).await
}

pub(super) async fn correct_gap(
    State(app): State<application::CorrectGap>,
    request: Request,
) -> Result<Response, Response> {
    let admission = crate::gap_edit::ReadAdmission::correction()
        .map_err(|error| ApiError(error).into_response())?;
    let input = read_json_before(request, admission.receive_by().into()).await?;
    Ok(app.call(admission, input).await.into_response())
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
) -> crate::http_result::ViewResult {
    app.call(command).await
}

// Mounted tests exercise the same process-wide admission slots.
#[cfg(test)]
pub(crate) static ENGINE_HTTP_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

static BROWSE_ENGINE_RECEIVE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

pub(super) async fn browse_engine_moves(
    State(app): State<application::BrowseEngineMoves>,
    request: Request,
) -> ViewResult {
    use crate::{
        opening_engine::{PROGRESSIVE_MEDIA_TYPE, progressive_single},
        tactic_worker_protocol::EngineReply,
    };
    use tokio::time::{Duration, Instant, timeout_at};

    let received_at = Instant::now();
    let progressive = request
        .headers()
        .get(axum::http::header::ACCEPT)
        .is_some_and(|value| value == PROGRESSIVE_MEDIA_TYPE);
    let receive_failure = |reply| {
        if progressive {
            progressive_single(reply)
        } else {
            Json(reply).into_response()
        }
    };
    let until = received_at + Duration::from_secs(1);
    let permit = BROWSE_ENGINE_RECEIVE.try_acquire();
    if Instant::now() >= until { return Ok(receive_failure(EngineReply::Unavailable)); }
    let Ok(permit) = permit else {
        return Ok(receive_failure(EngineReply::Busy));
    };
    let input = timeout_at(until, Json::from_request(request, &())).await;
    drop(permit);
    // A buffered extraction can win the first poll after its timer elapsed.
    match input {
        _ if Instant::now() >= until => Ok(receive_failure(EngineReply::Unavailable)),
        Ok(Ok(Json(input))) => app.call(input, received_at).await,
        Ok(Err(rejection)) => Ok(rejection.into_response()),
        Err(_) => Ok(receive_failure(EngineReply::Unavailable)),
    }
}

static THREAT_RECEIVE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

pub(super) async fn analyze_threat(
    State(app): State<application::AnalyzeThreat>,
    request: Request,
) -> Response {
    use std::time::Duration;
    use tokio::time::{Instant, timeout_at};

    let deadline = Instant::now() + Duration::from_millis(u64::from(crate::tactic_worker_protocol::THREAT_MAX_MILLIS));
    let permit = THREAT_RECEIVE.try_acquire();
    if Instant::now() >= deadline { return Json(threat_analysis::Reply::Unavailable).into_response(); }
    let Ok(_permit) = permit else {
        return Json(threat_analysis::Reply::Busy).into_response();
    };
    match timeout_at(deadline, Json::<threat_analysis::Request>::from_request(request, &())).await {
        _ if Instant::now() >= deadline => Json(threat_analysis::Reply::Unavailable).into_response(),
        Ok(Ok(Json(input))) => app.call(input, deadline).await.into_response(),
        Ok(Err(rejection)) => rejection.into_response(),
        Err(_) => Json(threat_analysis::Reply::Unavailable).into_response(),
    }
}

async fn similarity_input<T: serde::de::DeserializeOwned>(
    request: Request,
) -> Result<(crate::optional_read::Admission, T), Response> {
    let reader = crate::optional_read::Reader::RepertoireSimilarity;
    admitted_read_input(request, reader, reader.deadline()).await
}

pub(super) async fn browse_similar_moves(
    State(app): State<application::BrowseSimilarMoves>,
    request: Request,
) -> Result<Response, Response> {
    let (admission, input) = similarity_input(request).await?;
    Ok(app.call(admission, input).await.into_response())
}

pub(super) async fn opening_position_reply(
    State(app): State<application::OpeningPositionReply>,
    request: Request,
) -> Result<Response, Response> {
    let (admission, input) = similarity_input(request).await?;
    Ok(app.call(admission, input).await.into_response())
}

use crate::repertoire_consistency;

pub(super) async fn repertoire_review_disclosure(
    State(app): State<application::RepertoireReviewDisclosure>,
) -> ViewResult {
    app.call().await
}

async fn read_json_before<T: serde::de::DeserializeOwned>(
    request: Request,
    deadline: tokio::time::Instant,
) -> Result<T, Response> {
    let parsed = tokio::time::timeout_at(deadline, Json::<T>::from_request(request, &())).await;
    // A ready body can win the timeout poll even after suspension.
    match parsed {
        Ok(result) if tokio::time::Instant::now() < deadline => {
            result.map(|Json(input)| input).map_err(IntoResponse::into_response)
        }
        _ => Err(ApiError(crate::optional_read::Unavailable.into()).into_response()),
    }
}

async fn review_read_input<T: serde::de::DeserializeOwned>(
    request: Request,
    reader: crate::optional_read::Reader,
) -> Result<(crate::optional_read::Admission, T), Response> {
    let deadline = std::time::Instant::now() + repertoire_consistency::READ_TIME;
    admitted_read_input(request, reader, deadline).await
}

pub(super) async fn admitted_read_input<T: serde::de::DeserializeOwned>(
    request: Request,
    reader: crate::optional_read::Reader,
    deadline: std::time::Instant,
) -> Result<(crate::optional_read::Admission, T), Response> {
    let admission = crate::optional_read::Admission::new(reader, deadline)
        .map_err(|error| ApiError(error).into_response())?;
    Ok((admission, read_json_before(request, deadline.into()).await?))
}

pub(super) async fn repertoire_review_scan(
    State(app): State<application::RepertoireReviewScan>,
    request: Request,
) -> Result<Response, Response> {
    let (admission, input) =
        review_read_input(request, crate::optional_read::Reader::RepertoireReviewScan).await?;
    Ok(app.call(admission, input).await.into_response())
}

pub(super) async fn repertoire_review_offers(
    State(app): State<application::RepertoireReviewOffers>,
    request: Request,
) -> Result<Response, Response> {
    let (admission, input) =
        review_read_input(request, crate::optional_read::Reader::RepertoireReviewOffers).await?;
    Ok(app.call(admission, input).await.into_response())
}

pub(super) async fn repertoire_review_routes(
    State(app): State<application::RepertoireReviewRoutes>,
    request: Request,
) -> Result<Response, Response> {
    let (admission, input) =
        review_read_input(request, crate::optional_read::Reader::RepertoireReviewRoutes).await?;
    Ok(app.call(admission, input).await.into_response())
}

pub(super) async fn repertoire_review_engine(
    State(app): State<application::RepertoireReviewEngine>,
    request: Request,
) -> Result<Response, Response> {
    let admission = repertoire_consistency::ComparisonTurn::reserve()?;
    let input = read_json_before(request, admission.deadline).await?;
    Ok(app.call(admission, input).await.into_response())
}

pub(super) async fn repertoire_reply_comparison(
    State(app): State<application::RepertoireReplyComparison>,
    request: Request,
) -> Result<Response, Response> {
    let admission = repertoire_consistency::ComparisonTurn::reserve()?;
    let input = read_json_before(request, admission.deadline).await?;
    Ok(app.call(admission, input).await.into_response())
}

pub(super) async fn repertoire_review_preview(
    State(app): State<application::RepertoireReviewPreview>,
    request: Request,
) -> Result<Response, Response> {
    let (admission, input) =
        review_read_input(request, crate::optional_read::Reader::RepertoireReviewPreview).await?;
    Ok(app.call(admission, input).await.into_response())
}

pub(super) async fn repertoire_review_save(
    State(app): State<application::RepertoireReviewSave>,
    Json(input): Json<repertoire_consistency::Confirm>,
) -> ApiResult {
    app.call(input).await
}

pub(super) async fn create_variant(
    State(app): State<application::CreateOpeningVariant>,
    Json(input): Json<crate::opening_variants::Create>,
) -> ApiResult {
    app.call(input).await
}

pub(super) async fn preview_variant(
    State(app): State<application::PreviewVariantEdit>,
    request: Request,
) -> Result<Response, Response> {
    let reader = crate::optional_read::Reader::VariantPreview;
    let (admission, input) = admitted_read_input(request, reader, reader.deadline()).await?;
    Ok(app.call(admission, input).await.into_response())
}

pub(super) async fn compare_variant(
    State(app): State<application::CompareVariantEdit>,
    request: Request,
) -> Result<Response, Response> {
    let received = std::time::Instant::now();
    let reader = crate::optional_read::Reader::VariantCompare;
    let (admission, input) = admitted_read_input(request, reader, received + crate::optional_read::DEADLINE).await?;
    Ok(app.call(admission, received, input).await.into_response())
}

pub(super) async fn save_variant(
    State(app): State<application::SaveVariantEdit>,
    Json(input): Json<crate::variant_authoring::SaveDelivery>,
) -> ApiResult {
    app.call(input).await
}

pub(super) async fn list_variants(
    State(app): State<application::ListOpeningVariants>,
    Path((base, color)): Path<(String, String)>,
    axum::extract::Query(query): axum::extract::Query<crate::opening_variants::ListQuery>,
) -> ViewResult {
    app.call(base, color, query).await
}

pub(super) async fn list_variant_replacements(
    State(app): State<application::ListVariantReplacements>,
    Path(variant): Path<String>,
    axum::extract::Query(query): axum::extract::Query<crate::opening_variants::ListQuery>,
) -> ViewResult {
    app.call(variant, query).await
}

// Reserve the addressed lookup before polling its body. SQLite setup,
// shared worker wait and encoding all consume the same remaining budget.
async fn browse_input<T: serde::de::DeserializeOwned>(
    request: Request,
    reader: crate::optional_read::Reader,
) -> Result<(crate::optional_read::Admission, T), Response> {
    use crate::optional_read::{Admission, DEADLINE, Unavailable};
    let deadline = std::time::Instant::now() + DEADLINE;
    let admission = Admission::new(reader, deadline).map_err(|e| ApiError(e).into_response())?;
    let Json(input) = tokio::time::timeout_at(deadline.into(), Json::from_request(request, &()))
        .await
        .map_err(|_| ApiError(Unavailable.into()).into_response())?
        .map_err(IntoResponse::into_response)?;
    Ok((admission, input))
}

pub(super) async fn opening_book(
    State(app): State<application::OpeningBrowser>,
    request: Request,
) -> Result<Response, Response> {
    let (admission, input) =
        browse_input(request, crate::optional_read::Reader::OpeningBrowser).await?;
    Ok(app.book(admission, input).await.into_response())
}

pub(super) async fn opening_conflict(
    State(app): State<application::OpeningBrowser>,
    request: Request,
) -> Result<Response, Response> {
    let (admission, input) =
        browse_input(request, crate::optional_read::Reader::OpeningBrowserConflict).await?;
    Ok(app.conflict(admission, input).await.into_response())
}

static MAIA_RECEIVE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
static EXPLORER_RECEIVE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

async fn analysis_input<T: serde::de::DeserializeOwned, V: serde::Serialize>(
    request: Request,
    lane: &tokio::sync::Semaphore,
    busy: V,
    unavailable: V,
) -> Result<(T, tokio::time::Instant), Response> {
    let start = tokio::time::Instant::now();
    let until = start + std::time::Duration::from_secs(1);
    let permit = lane.try_acquire();
    if tokio::time::Instant::now() >= until {
        return Err(Json(unavailable).into_response());
    }
    let Ok(_permit) = permit else {
        return Err(Json(busy).into_response());
    };
    // Tokio can poll a ready extraction before its expired timer. Both
    // accepted and rejected bodies must still be timely at delivery.
    match tokio::time::timeout_at(until, Json::<T>::from_request(request, &())).await {
        Ok(result) if tokio::time::Instant::now() < until => result
            .map(|Json(input)| (input, start))
            .map_err(IntoResponse::into_response),
        _ => Err(Json(unavailable).into_response()),
    }
}

pub(super) async fn opening_maia(request: Request) -> Result<Response, Response> {
    use crate::opening_maia::View;
    let (input, start) = analysis_input(request, &MAIA_RECEIVE, View::Busy, View::Unavailable).await?;
    Ok(crate::opening_maia::read_from(input, start).await.map(Json).map_err(ApiError).into_response())
}

pub(super) async fn explorer_moves(
    State(app): State<application::ExplorerProvider>,
    request: Request,
) -> Result<Response, Response> {
    use crate::explorer_provider::View;
    let (input, start) = analysis_input(request, &EXPLORER_RECEIVE, View::Busy, View::Unavailable).await?;
    Ok(app.moves(input, start).await.into_response())
}

pub(super) async fn explorer_connection(
    State(app): State<application::ExplorerProvider>,
) -> Result<Response, ApiError> {
    Ok(([(CACHE_CONTROL, "no-store")], app.connection(None).await?).into_response())
}

pub(super) async fn save_explorer_connection(
    State(app): State<application::ExplorerProvider>,
    Json(command): Json<crate::explorer_provider::ConnectionCommand>,
) -> Result<Json<crate::explorer_provider::ConnectionStatus>, ApiError> {
    app.connection(Some(command)).await
}

pub(super) async fn opening_anchor(
    State(app): State<application::OpeningBrowser>,
    request: Request,
) -> Result<Response, Response> {
    let (admission, input) =
        browse_input(request, crate::optional_read::Reader::OpeningBrowserAnchor).await?;
    Ok(app.anchor(admission, input).await.into_response())
}

#[cfg(test)]
#[path = "http_analysis_tests.rs"]
mod tests;

#[cfg(test)]
async fn send_test_request<S>(mut router: S, request: Request) -> anyhow::Result<Response>
where S: axum::ServiceExt<Request, Response = Response, Error = std::convert::Infallible> {
    Ok(router.call(request).await?)
}

#[cfg(test)]
pub(super) async fn post_gap_preview(
    app: &crate::App,
    draft: &impl serde::Serialize,
    replacements: &crate::opening_replacement::Choices,
) -> anyhow::Result<serde_json::Value> {
    use axum::{body::{Body, to_bytes}, http::header};
    let directory = tempfile::tempdir()?;
    let mut input = serde_json::to_value(draft)?;
    if !replacements.is_empty() {
        input["replacements"] = serde_json::to_value(replacements)?;
    }
    let request = Request::post("/api/coverage/preview")
        .header(header::HOST, "127.0.0.1:0")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&input)?))?;
    let reply = send_test_request(crate::router(directory.path(), 0, app.clone()), request).await?;
    let status = reply.status();
    let bytes = to_bytes(reply.into_body(), crate::optional_read::MAX_JSON).await?;
    assert_eq!(status, axum::http::StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
    Ok(serde_json::from_slice(&bytes)?)
}

#[cfg(test)]
#[tokio::test]
async fn disposable_posts_reserve_before_receiving_a_body() -> anyhow::Result<()> {
    use crate::optional_read::Reader;
    use axum::{body::Body, http::{StatusCode, header}};
    let root = tempfile::tempdir()?;
    let database = root.path().join("ingress.sqlite");
    let db = crate::db::Database::init(&database)?;
    let line = crate::catalog::OpeningInput {
        name: "Sicilian".into(), color: "white".into(), start_at: 0,
        route: crate::chess::Route { fen: String::new(), moves: vec!["e2e4".into(), "c7c5".into(), "g1f3".into()] },
    };
    let repertoire = crate::catalog::save_opening(&db, &line, None)?;
    let fen = crate::chess::fen(&crate::chess::board_at(&line.route, 0)?);
    let command = serde_json::json!({
        "dataset": crate::db::dataset(&db)?, "repertoire": repertoire, "color": "white",
        "request": "abcd".repeat(8), "notes": [{"fen":fen,"movement":"a2a3","expected":0,
            "note":{"text":"Try e4","shapes":[]}}]
    });
    let writer = crate::writer::Writer::start(db, None)?;
    let app = std::sync::Arc::new(crate::Runtime::new(database, writer.clone(), None));
    let router = crate::router(root.path(), 0, app);
    let post = |path: &str, body| send_test_request(router.clone(), Request::post(format!("/api/{path}"))
        .header(header::HOST, "127.0.0.1:0")
        .header(header::CONTENT_TYPE, "application/json")
        .body(body).unwrap());
    let incomplete = || Body::from_stream(futures_util::stream::pending::<Result<axum::body::Bytes, std::io::Error>>());
    // Preview must never occupy the durable import's receive permit.
    let note_path = "openings/mistake-notes";
    let mut preview = Box::pin(post("openings/mistake-notes/preview", incomplete()));
    assert!(preview.as_mut().poll(&mut std::task::Context::from_waker(std::task::Waker::noop())).is_pending());
    let mut receipt = None;
    for _ in 0..2 {
        let response = post(note_path, Body::from(command.to_string())).await?;
        assert_eq!(response.status(), StatusCode::OK, "held preview denied import or replay");
        let reply: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 4096).await?)?;
        assert_eq!(reply["saved"], 1);
        assert_eq!(reply["request"], command["request"]);
        assert_eq!(receipt.get_or_insert(reply.clone()), &reply);
    }
    drop(preview);
    let mut upload = Box::pin(post(note_path, incomplete()));
    assert!(upload.as_mut().poll(&mut std::task::Context::from_waker(std::task::Waker::noop())).is_pending());
    assert_eq!(post(note_path, Body::from("{")).await?.status(), StatusCode::SERVICE_UNAVAILABLE);
    let mut input = command.clone();
    input.as_object_mut().unwrap().remove("request");
    input["notes"] = serde_json::json!([{"fen":fen,"movement":"a2a3"}]);
    let response = post("openings/mistake-notes/preview", Body::from(input.to_string())).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let reply: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 4096).await?)?;
    assert_eq!(reply["notes"][0]["revision"], 1);
    assert_eq!(reply["notes"][0]["note"]["text"], "Try e4");
    drop(upload);
    let mut unreserved = Vec::new();
    for (path, reader) in [
        ("openings/mistake-notes/preview", Reader::StudyCardNotes),
        ("spar/report", Reader::SparReport), ("spar/evidence", Reader::SparReport),
        ("spar/review", Reader::SparReport), ("openings/misses/preview", Reader::OpeningMissPreview),
        ("openings/patterns", Reader::OpeningPatterns), ("coverage/priority", Reader::CoverageGaps),
    ] {
        let mut pending = Box::pin(post(path, incomplete()));
        assert!(pending.as_mut().poll(&mut std::task::Context::from_waker(std::task::Waker::noop())).is_pending());
        let slot = reader.slot();
        if slot.available_permits() != 0 {
            unreserved.push(path);
            continue;
        }
        let busy = tokio::time::timeout(std::time::Duration::from_millis(100), post(path, incomplete())).await??;
        assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
        drop(pending);
        assert_eq!(slot.available_permits(), 1);
        let expired = tokio::time::timeout(std::time::Duration::from_secs(2), post(path, incomplete())).await??;
        assert_eq!(expired.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert_eq!(slot.available_permits(), 1);
        assert_eq!(post(path, Body::from("{")).await?.status(), StatusCode::BAD_REQUEST);
        assert_eq!(slot.available_permits(), 1);
    }
    // Exercise the HTTP adapter, including routes that have no SQLite
    // Reader. A malformed second body must be refused before extraction.
    for path in [
        "openings/edit/preview", "coverage/variants/preview", "coverage/variants/compare",
        "coverage/preview", "coverage/correct", "coverage",
    ] {
        let mut pending = Box::pin(post(path, incomplete()));
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(pending.as_mut().poll(&mut context).is_pending(), "{path}");
        // Optional previews must never occupy the durable opening save slot.
        assert_eq!(post("openings", Body::from("{")).await?.status(),
            StatusCode::BAD_REQUEST, "held {path} denied opening save admission");
        let busy = tokio::time::timeout(std::time::Duration::from_millis(100), post(path, Body::from("{"))).await??;
        if busy.status() != StatusCode::SERVICE_UNAVAILABLE {
            assert_eq!(busy.status(), StatusCode::BAD_REQUEST, "{path}");
            unreserved.push(path);
            continue;
        }
        drop(pending);
        assert_eq!(post(path, Body::from("{")).await?.status(), StatusCode::BAD_REQUEST, "{path}");
        let expired = tokio::time::timeout(std::time::Duration::from_millis(2300), post(path, incomplete())).await??;
        assert_eq!(expired.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert_eq!(post(path, Body::from("{")).await?.status(), StatusCode::BAD_REQUEST, "{path}");
    }
    writer.close();
    assert!(unreserved.is_empty(), "held body outside admission: {unreserved:?}");
    Ok(())
}
