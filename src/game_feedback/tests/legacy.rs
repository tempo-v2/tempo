use super::*;

fn predecessor(db: &Connection) -> Result<Pair> {
    let pair = Pair {
        game: game(db, "1. d4 d5")?,
        repertoire: opening(db, "Prepared", "white", &["e2e4", "e7e5", "g1f3"])?,
    };
    assert_eq!(
        db.execute(
            "INSERT INTO mismatches SELECT ?1,0,position_id,repertoire_id,answer_version,'d2d4',1
             FROM cards WHERE repertoire_id=?2 AND answers=json_array('e2e4')",
            (&pair.game, &pair.repertoire),
        )?,
        1
    );
    Ok(pair)
}

#[tokio::test]
async fn blind_feedback_status_ignores_predecessor_verdict() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("blind.sqlite");
    let mut db = Database::init(&path)?;
    let pair = predecessor(&db)?;
    let dataset = db::dataset(&db)?;
    let now = chrono::Utc::now().timestamp();
    db.execute(
        "INSERT INTO learning SELECT id,5,3,?1,?1 FROM cards WHERE answers=json_array('e2e4')",
        [now - 86400],
    )?;
    db.execute("UPDATE new_opening_settings SET opening_limit=0", [])?;
    while !crate::queue_store::seed_batch(&mut db)? {}
    crate::daily_store::prepare_required_test_day(&mut db, now)?;
    let writer = crate::writer::Writer::start(db, None)?;
    let (_ready, worker) = tokio::sync::watch::channel(true);
    let app = Arc::new(crate::Runtime::new(path, writer, None).with_games_worker(worker));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let server =
        tokio::spawn(axum::serve(listener, crate::router(dir.path(), port, app)).into_future());
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(4))
        .no_proxy()
        .build()?;
    let base = format!("http://127.0.0.1:{port}/api");
    let next: Value = client
        .post(format!("{base}/study/next"))
        .json(&json!({"dataset":dataset,"after":null}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(next["opening"]["role"], "scheduled");
    assert!(next["opening"]["guide"].is_null());
    let url = format!(
        "{base}/games/archive/{}/feedback/{}",
        pair.game, pair.repertoire
    );
    let read: Value = client
        .get(format!("{url}?dataset={dataset}"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(read["state"], "not_compared");
    let accepted: Value = client
        .post(&url)
        .json(&json!({"dataset":dataset,"revision":read["revision"]}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    server.abort();
    assert_eq!(accepted["state"], "queued");
    assert_eq!(
        (read.get("legacy_only"), accepted.get("legacy_only")),
        (None, None),
        "GET and Compare must disclose no predecessor verdict"
    );
    Ok(())
}

#[test]
fn predecessor_observations_cannot_gate_compare_or_replay() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = Database::init(&dir.path().join("independent.sqlite"))?;
    let pair = predecessor(&db)?;
    let dataset = db::dataset(&db)?;
    let revision = catalog::authored_reply_revision(&db, &pair.repertoire)?;
    db.flush_prepared_statement_cache();
    db.authorizer(Some(|event: AuthContext<'_>| match event.action {
        AuthAction::Read {
            table_name: "mismatches",
            ..
        } => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    let compare = |db: &mut Connection| {
        request(
            db,
            pair.clone(),
            Request {
                dataset: dataset.clone(),
                revision,
                generation: None,
            },
        )
    };
    let accepted = compare(&mut db)?;
    assert_eq!(accepted.state, State::Queued);
    assert_eq!(accepted.generation, Some(1));
    let changes = db.total_changes();
    let replay = compare(&mut db)?;
    assert_eq!(replay.generation, accepted.generation);
    assert_eq!(get(&mut db, &pair)?.status.generation, accepted.generation);
    assert_eq!(db.total_changes(), changes);
    db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM mismatches WHERE detector_version=1 AND played_move='d2d4'",
            [],
            |row| row.get::<_, i64>(0),
        )?,
        1
    );
    Ok(())
}
