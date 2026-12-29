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
