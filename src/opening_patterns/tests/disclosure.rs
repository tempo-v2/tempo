use super::*;
use std::sync::Arc;

#[tokio::test]
async fn scheduled_answers_are_withheld_across_reports_and_cache_hits() -> Result<()> {
    let mut failures = Vec::new();
    for deep in [false, true] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("reports.sqlite");
        let mut db = db::Database::init(&path)?;
        let rep = save_main_line(&db)?;
        let dataset = db::dataset(&db)?;
        let scope = Scope {
            dataset: dataset.clone(),
            repertoire: rep.clone(),
            color: "white".into(),
        };
        let game = archive(
            &db,
            "Other",
            if deep {
                "1. e4 e5 2. Nf3 Nc6 3. Bb5 a6"
            } else {
                "1. d4 d5 2. c4 e6"
            },
        )?;
        crate::game_feedback::tests::complete(
            &mut db,
            &crate::game_feedback::Pair {
                game: game.clone(),
                repertoire: rep.clone(),
            },
        )?;
        let now = chrono::Utc::now().timestamp();
        let answer = if deep { "f1c4" } else { "e2e4" };
        db.execute(
            "INSERT INTO learning SELECT id,5,3,?1,?1 FROM cards WHERE answers=json_array(?2)",
            (now - 86400, answer),
        )?;
        db.execute("UPDATE new_opening_settings SET opening_limit=0", [])?;
        while !crate::queue_store::seed_batch(&mut db)? {}
        crate::daily_store::prepare_required_test_day(&mut db, now)?;
        let writer = writer::Writer::start(db, None)?;
        let w = writer.clone();
        let file = path.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let reader = db::Database::read(&file)?;
            let (_keep, stop) = watch::channel(false);
            turn(
                &reader,
                &w,
                &scope,
                Source::Games,
                &mut BookCache(None),
                &stop,
                Instant::now() + TURN,
            )?;
            Ok(())
        })
        .await??;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let app = Arc::new(crate::Runtime::new(path.clone(), writer.clone(), None));
        let server =
            tokio::spawn(axum::serve(listener, crate::router(dir.path(), port, app)).into_future());
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(4))
            .no_proxy()
            .build()?;
        let base = format!("http://127.0.0.1:{port}/api");
        let get = async |url: &str| -> Result<(u16, Value)> {
            let r = client.get(url).send().await?;
            Ok((r.status().as_u16(), r.json().await?))
        };
        let archive = format!("{base}/games/archive/{game}");
        let review = format!("{archive}/opening-review/{rep}?dataset={dataset}");
        let feedback = format!("{archive}/feedback/{rep}?dataset={dataset}");
        let patterns = format!(
            "{base}/openings/patterns?dataset={dataset}&repertoire={rep}&color=white&days=30"
        );
        let (_, prior) = get(&review).await?;
        let (_, report) = get(&feedback).await?;
        let (_, rows) = get(&patterns).await?;
        let san = if deep { "Bc4" } else { "e4" };
        assert_eq!(prior["prepared"][0], san);
        assert_eq!(
            report["report"]["decisions"][if deep { 2 } else { 0 }]["expected"]["uci"],
            answer
        );
        assert_eq!(rows["rows"][0]["expected"], san);
        let mut v: Value = client
            .post(format!("{base}/study/next"))
            .json(&json!({"dataset":dataset,"after":null}))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let play = async |v: &Value, action: Value| -> Result<Value> {
            let input = json!({"dataset":dataset,"run":v["opening"]["run"],"revision":v["opening"]["revision"],"action":action});
            let response: Value = client
                .post(format!("{base}/study/opening-line"))
                .json(&input)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            Ok(response["view"].clone())
        };
        if deep {
            for kind in ["replay", "advance", "replay", "advance"] {
                v = play(&v, json!({"kind":kind})).await?;
            }
        }
        assert_eq!(v["opening"]["role"], "scheduled");
        assert!(v["opening"]["guide"].is_null());
        let current = get(&format!("{base}/study")).await?;
        let cached = format!("{review}&known_basis={}", prior["basis"].as_str().unwrap());
        let generation = format!(
            "{feedback}&known_result={}",
            report["completed"]["generation"]
        );
        let detail = format!(
            "{patterns}&pattern={}",
            rows["rows"][0]["id"].as_str().unwrap()
        );
        for (name, url) in [
            ("review", &review),
            ("cached", &cached),
            ("feedback", &feedback),
            ("generation", &generation),
            ("patterns", &patterns),
            ("detail", &detail),
        ] {
            let (status, result) = get(url).await?;
            if status != 409 || result["code"] != "opening_answer_withheld" {
                failures.push((san, name, status));
            }
        }
        assert_eq!(get(&format!("{archive}?dataset={dataset}")).await?.0, 200);
        assert_eq!(get(&format!("{patterns}&provider=chesscom")).await?.0, 200);
        assert_eq!(get(&format!("{base}/study")).await?, current);
        let accepted = play(&v, json!({"kind":"play","movement":answer})).await?;
        assert_eq!(accepted["opening"]["feedback"]["rating"], "Good");
        for url in [&review, &feedback, &patterns, &detail] {
            assert_eq!(get(url).await?.0, 200);
        }
        server.abort();
        writer.close();
    }
    assert!(
        failures.is_empty(),
        "blind reports returned answers or validated prior caches: {failures:?}"
    );
    Ok(())
}
