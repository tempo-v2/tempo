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
    Json(input): Json<PriorityRefresh>,
) -> ApiResult {
    app.call(input.dataset).await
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
    Json(scan): Json<crate::coverage::Scan>,
) -> ApiResult {
    app.call(scan).await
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

pub(super) async fn browse_similar_moves(
    axum::extract::State(app): axum::extract::State<application::BrowseSimilarMoves>,
    axum::Json(request): axum::Json<crate::repertoire_similarity::BrowseRequest>,
) -> crate::http_result::ViewResult {
    app.call(request).await
}

pub(super) async fn opening_position_reply(
    State(app): State<application::OpeningPositionReply>,
    Json(input): Json<crate::repertoire_similarity::PositionReplyRequest>,
) -> ViewResult {
    app.call(input).await
}

use crate::repertoire_consistency;

pub(super) async fn repertoire_review_scan(
    State(app): State<application::RepertoireReviewScan>,
    Json(request): Json<repertoire_consistency::ScanRequest>,
) -> ViewResult {
    app.call(request).await
}

pub(super) async fn repertoire_review_offers(
    State(app): State<application::RepertoireReviewOffers>,
    Json(request): Json<repertoire_consistency::OffersRequest>,
) -> ViewResult {
    app.call(request).await
}

pub(super) async fn repertoire_review_routes(
    State(app): State<application::RepertoireReviewRoutes>,
    Json(address): Json<repertoire_consistency::Address>,
) -> ViewResult {
    app.call(address).await
}

pub(super) async fn repertoire_review_engine(
    State(app): State<application::RepertoireReviewEngine>,
    Json(address): Json<repertoire_consistency::Address>,
) -> ViewResult {
    app.call(address).await
}

pub(super) async fn repertoire_reply_comparison(
    State(app): State<application::RepertoireReplyComparison>,
    Json(input): Json<repertoire_consistency::CompareTargets>,
) -> ViewResult {
    app.call(input).await
}

pub(super) async fn repertoire_review_preview(
    State(app): State<application::RepertoireReviewPreview>,
    Json(edit): Json<repertoire_consistency::Edit>,
) -> ViewResult {
    app.call(edit).await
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
    Json(input): Json<crate::variant_authoring::Preview>,
) -> ApiResult {
    app.call(input).await
}

pub(super) async fn compare_variant(
    State(app): State<application::CompareVariantEdit>,
    Json(input): Json<crate::variant_authoring::Compare>,
) -> ApiResult {
    app.call(input).await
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
mod tests {
    use super::*;
    use crate::opening_engine::PROGRESSIVE_MEDIA_TYPE;
    use axum::{
        body::Body,
        http::{StatusCode, header},
    };

    #[tokio::test]
    async fn analysis_bounds_reception_before_provider_dispatch() -> Result<()> {
        let _exclusive = crate::explorer_provider::CREDENTIAL_TEST.lock().await;
        use std::time::Duration;
        async fn send<S>(mut router: S, request: Request) -> Result<Response>
        where
            S: axum::ServiceExt<Request, Response = Response, Error = std::convert::Infallible>,
        {
            Ok(router.call(request).await?)
        }

        let directory = tempfile::tempdir()?;
        let database = directory.path().join("fixture.sqlite3");
        let db = crate::Database::init(&database)?;
        let app = std::sync::Arc::new(crate::Runtime::new(
            database,
            crate::writer::Writer::start(db, None)?,
            None,
        ));
        let router = crate::router(std::path::Path::new("."), 0, app);
        async fn kind(response: Response) -> Result<String> {
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), 256).await?;
            Ok(serde_json::from_slice::<serde_json::Value>(&bytes)?["kind"].as_str().unwrap().to_owned())
        }
        for (source, other) in [("maia", "explorer"), ("explorer", "maia")] {
            let request = |name: &str, body| {
                Request::post(format!("/api/openings/{name}"))
                    .header(header::HOST, "127.0.0.1:0")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(body)
            };
            let slow = Body::from_stream(futures_util::stream::pending::<
                Result<axum::body::Bytes, std::io::Error>,
            >());
            let mut pending = Box::pin(send(router.clone(), request(source, slow)?));
            assert!(tokio::time::timeout(Duration::from_millis(10), &mut pending).await.is_err());
            let probe = |name| send(router.clone(), request(name, Body::from("{")).unwrap());
            assert_eq!(probe(other).await?.status(), StatusCode::BAD_REQUEST);
            assert_eq!(kind(probe(source).await?).await?, "busy");
            // Poll the other receiver only once until its deadline has passed.
            // Malformed JSON is then ready before Tokio polls its timeout.
            let (tx, rx) = tokio::sync::oneshot::channel();
            let body = Body::from_stream(futures_util::stream::once(async {
                Ok::<_, std::io::Error>(rx.await.unwrap())
            }));
            let mut delayed = Box::pin(send(router.clone(), request(other, body)?));
            let mut context = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(delayed.as_mut().poll(&mut context).is_pending());
            tx.send(axum::body::Bytes::from_static(b"{")).unwrap();
            let resume = tokio::time::Instant::now() + Duration::from_secs(1);
            let expired = tokio::time::timeout(Duration::from_secs(2), pending).await??;
            assert_eq!(kind(expired).await?, "unavailable");
            tokio::time::sleep_until(resume).await;
            assert_eq!(kind(delayed.await?).await?, "unavailable");
            assert_eq!(probe(source).await?.status(), StatusCode::BAD_REQUEST);
            assert_eq!(probe(other).await?.status(), StatusCode::BAD_REQUEST);
        }
        Ok(())
    }

    #[tokio::test]
    async fn browsing_reserves_before_receiving_and_times_out_slow_bodies() -> Result<()> {
        use crate::optional_read::Reader;
        use std::time::Duration;
        async fn send<S>(mut router: S, request: Request) -> Result<Response>
        where
            S: axum::ServiceExt<Request, Response = Response, Error = std::convert::Infallible>,
        {
            Ok(router.call(request).await?)
        }

        let directory = tempfile::tempdir()?;
        let database = directory.path().join("fixture.sqlite3");
        let db = crate::Database::init(&database)?;
        let dataset = crate::db::dataset(&db)?;
        let observer = crate::db::Database::read(&database)?;
        let version = || observer.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0));
        let app = std::sync::Arc::new(crate::Runtime::new(
            database,
            crate::writer::Writer::start(db, None)?,
            None,
        ));
        let router = crate::router(std::path::Path::new("."), 0, app);
        for (suffix, reader) in [
            ("", Reader::OpeningBrowser),
            ("/anchor", Reader::OpeningBrowserAnchor),
            ("/conflict", Reader::OpeningBrowserConflict),
        ] {
            let request = |body| {
                Request::post(format!("/api/openings/browse{suffix}"))
                    .header(header::HOST, "127.0.0.1:0")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(body)
            };
            let slow = Body::from_stream(futures_util::stream::pending::<
                Result<axum::body::Bytes, std::io::Error>,
            >());
            let mut pending = Box::pin(send(router.clone(), request(slow)?));
            assert!(tokio::time::timeout(Duration::from_millis(10), &mut pending).await.is_err());
            assert_eq!(reader.slot().available_permits(), 0, "unadmitted body {suffix}");
            let busy = send(router.clone(), request(Body::from("{"))?).await?;
            assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
            let expired = tokio::time::timeout(Duration::from_millis(600), pending).await??;
            assert_eq!(expired.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(reader.slot().available_permits(), 1);
            let rejected = send(router.clone(), request(Body::from("{"))?).await?;
            assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
        }
        let browse = async |suffix: &str, body: serde_json::Value| -> Result<serde_json::Value> {
            let request = Request::post(format!("/api/openings/browse{suffix}"))
                .header(header::HOST, "127.0.0.1:0")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))?;
            let reply = send(router.clone(), request).await?;
            assert_eq!(reply.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(reply.into_body(), 2 * 1024 * 1024).await?;
            Ok(serde_json::from_slice(&bytes)?)
        };
        let before = version()?;
        // An unrelated route being saturated cannot block a book snapshot.
        let held = Reader::OpeningBrowserConflict.slot().try_acquire()?;
        let page = serde_json::json!({"dataset": dataset, "moves": []});
        let other = browse("", serde_json::json!({"dataset": "different", "moves": []})).await?;
        assert_eq!(other["kind"], "other_dataset");
        let initial = browse("", page.clone()).await?;
        assert_eq!(initial["kind"], "page");
        assert_eq!(initial["replies_withheld"], false);
        assert!(initial["disclosure_basis"].is_string());
        drop(held);
        assert_eq!(version()?, before);

        // A real blind exercise intervenes between pages. All three routes
        // must see the new disclosure basis, even for a nonexistent book.
        let mut fixture = crate::db::Database::open(&directory.path().join("fixture.sqlite3"))?;
        crate::opening_disclosure_tests::issue_blind_position(&mut fixture, &[], "e2e4")?;
        let before = version()?;
        let book = serde_json::json!({"id": "unknown", "color": "white"});
        let stale = browse("", serde_json::json!({
            "dataset": dataset, "moves": [], "after": book,
            "disclosure_basis": initial["disclosure_basis"]
        })).await?;
        assert_eq!(stale["kind"], "changed");
        assert_eq!(browse("", page).await?["replies_withheld"], true);
        let mut guess = serde_json::json!({"dataset": dataset, "moves": ["e2e4"], "book": book});
        assert_eq!(browse("/anchor", guess.clone()).await?["kind"], "withheld");
        guess["start_at"] = 0.into();
        assert_eq!(browse("/conflict", guess).await?["kind"], "withheld");
        assert_eq!(version()?, before);
        let source = include_str!("application.rs").split_whitespace().collect::<String>();
        for access in ["|db,", "|db|", "admission.project(", "optional_read::read", "optional_read::project", ".unchecked_transaction("] {
            assert!(!source.contains(access), "application owns SQLite callback: {access}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn progressive_engine_receive_failures_use_one_ndjson_frame() -> Result<()> {
        let _engine_http = crate::http_analysis::ENGINE_HTTP_TEST.lock().await;
        async fn send<S>(mut router: S, request: Request) -> Result<Response>
        where
            S: axum::ServiceExt<Request, Response = Response, Error = std::convert::Infallible>,
        {
            Ok(router.call(request).await?)
        }

        let directory = tempfile::tempdir()?;
        let database = directory.path().join("fixture.sqlite3");
        let db = crate::Database::init(&database)?;
        let app = std::sync::Arc::new(crate::Runtime::new(
            database,
            crate::writer::Writer::start(db, None)?,
            None,
        ));
        let router = crate::router(std::path::Path::new("."), 0, app);
        let request = |accept: &str, body| {
            Request::post("/api/openings/engine-moves")
                .header(header::HOST, "127.0.0.1:0")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, accept)
                .body(body)
        };

        let permit = BROWSE_ENGINE_RECEIVE.try_acquire()?;
        for media_type in [PROGRESSIVE_MEDIA_TYPE, "application/json"] {
            let response = send(router.clone(), request(media_type, Body::empty())?).await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_TYPE], media_type);
            let bytes = axum::body::to_bytes(response.into_body(), 1024).await?;
            assert_eq!(bytes.ends_with(b"\n"), media_type == PROGRESSIVE_MEDIA_TYPE);
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&bytes)?["status"],
                "busy"
            );
        }
        drop(permit);

        let pending = futures_util::stream::pending::<Result<axum::body::Bytes, std::io::Error>>();
        let move_analysis = serde_json::json!({
            "fen": crate::chess::fen(&pgn_reader::shakmaty::Chess::default()),
            "move_analysis": true,
        });
        for body in [
            Body::from_stream(pending),
            Body::from(serde_json::to_vec(&move_analysis)?),
        ] {
            let response = send(router.clone(), request(PROGRESSIVE_MEDIA_TYPE, body)?).await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_TYPE], PROGRESSIVE_MEDIA_TYPE);
            let bytes = axum::body::to_bytes(response.into_body(), 1024).await?;
            assert_eq!(bytes.as_ref(), b"{\"status\":\"unavailable\"}\n");
        }
        // Hold polling, not body delivery. Tokio can observe ready bytes
        // before its elapsed timer when this future is next polled.
        let delayed = |path: &'static str, accept: &'static str, data: String, seconds| {
            let routes = router.clone();
            async move {
                let (tx, rx) = tokio::sync::oneshot::channel();
                let body = Body::from_stream(futures_util::stream::once(async {
                    Ok::<_, std::io::Error>(rx.await.unwrap())
                }));
                let request = Request::post(path)
                    .header(header::HOST, "127.0.0.1:0")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::ACCEPT, accept)
                    .body(body)?;
                let mut pending = Box::pin(send(routes, request));
                assert!(pending.as_mut().poll(&mut std::task::Context::from_waker(std::task::Waker::noop())).is_pending());
                tx.send(axum::body::Bytes::from(data)).unwrap();
                tokio::time::sleep(std::time::Duration::from_secs(seconds)).await;
                let reply = pending.await?;
                let headers_match = reply.headers()[header::CONTENT_TYPE] == accept;
                let status = reply.status();
                let bytes = axum::body::to_bytes(reply.into_body(), 2048).await?;
                Ok::<_, anyhow::Error>(status == StatusCode::OK && headers_match
                    && bytes.ends_with(b"\n") == (accept == PROGRESSIVE_MEDIA_TYPE)
                    && serde_json::from_slice::<serde_json::Value>(&bytes)?["status"] == "unavailable")
            }
        };
        let dispatches = || (crate::opening_engine::DISPATCHES.get(), crate::threat_analysis::DISPATCHES.get());
        let before = dispatches();
        let ordinary = serde_json::json!({"fen":move_analysis["fen"]}).to_string();
        let moves = async {
            let mut seen = Vec::new();
            for (accept, valid) in [(PROGRESSIVE_MEDIA_TYPE, move_analysis.to_string()), ("application/json", ordinary.clone())] {
                let malformed = send(router.clone(), request(accept, Body::from("{"))?).await?;
                assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
                for data in [valid, "{".into()] {
                    seen.push(delayed("/api/openings/engine-moves", accept, data, 1).await?);
                }
            }
            Ok::<_,anyhow::Error>(seen)
        };
        let threats = async {
            let mut seen = Vec::new();
            for data in [ordinary.clone(), "{".into()] {
                seen.push(delayed("/api/analysis/threat", "application/json", data, 5).await?);
            }
            Ok::<_,anyhow::Error>(seen)
        };
        let (moves, threats) = tokio::try_join!(moves, threats)?;
        assert_eq!((dispatches(), moves, threats), (before, vec![true; 4], vec![true; 2]));
        Ok(())
    }
}
