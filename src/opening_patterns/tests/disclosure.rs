use super::*;
use std::sync::Arc;

#[tokio::test]
async fn scheduled_answers_are_withheld_across_reports_and_cache_hits() -> Result<()> {
    let mut failures = Vec::new();
    for (deep, prefix) in [(false, false), (true, false), (false, true)] {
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
            if deep || prefix {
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
        let card: String = db.query_row(
            "SELECT id FROM cards WHERE answers=json_array(?1)",
            [answer],
            |r| r.get(0),
        )?;
        let request = "12345678-1234-1234-1234-000000000001";
        let manual = json!({"dataset": dataset, "card_id":card,"request_id":request,
            "source":{"kind":"manual","event_id":"87654321-1234-1234-1234-000000000001"}});
        let mut fresh = manual.clone();
        fresh["request_id"] = json!("12345678-1234-1234-1234-000000000002");
        fresh["source"]["event_id"] = json!("87654321-1234-1234-1234-000000000002");
        let command = crate::opening_miss::preview(
            &mut db,
            serde_json::from_value(manual.clone())?,
        )?["command"]
            .clone();
        let apply: crate::opening_miss::Command = serde_json::from_value(command.clone())?;
        let crate::opening_miss::Prepared::Apply(apply) = apply.prepare(&mut db)? else {
            panic!("fresh event")
        };
        let accepted_miss = apply.accept(&mut db)?;
        assert_eq!(accepted_miss["receipt"]["target"]["expected_uci"], answer);
        db.execute_batch("INSERT INTO book_miss_preparations VALUES('prior');
          INSERT INTO book_miss_run(singleton,run,phase,as_of,first_day,last_day,authoring,cutoff,future_after)
          VALUES(1,'prior','done',0,'2026-12-01','2026-12-29',0,0,0)")?;
        db.execute(
            "INSERT INTO book_miss_item(run,cohort,ordinal,game_id,day,result,detail)
            VALUES('prior','backfill',1,?1,'2026-12-03','again',?2)",
            (&game, json!({"target": command["target"], "ply": if deep { 4 } else { 0 },
                "origin":crate::games::miss_origin(&db,&game)?,
                "played_uci":if deep {"f1b5"} else {"d2d4"}, "planned_effect":"again",
                "receipt_request":request, "priority":accepted_miss["receipt"]["priority"]}).to_string()),
        )?;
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
        let san = if deep || prefix { "Bc4" } else { "e4" };
        assert_eq!(prior["prepared"][0], san);
        let backfill = format!("{base}/openings/book-backfill?dataset={dataset}");
        let receipt = format!("{base}/openings/misses/receipts/{request}?dataset={dataset}");
        let post = async |path: &str, input: &Value| -> Result<(u16, Value)> {
            let response = client
                .post(format!("{base}/openings/{path}"))
                .json(input)
                .send()
                .await?;
            Ok((response.status().as_u16(), response.json().await?))
        };
        let page = get(&backfill).await?;
        assert_eq!(
            page.1["items"][0]["detail"]["target"]["expected_uci"],
            answer
        );
        let prior_receipt = get(&receipt).await?;
        assert_eq!(prior_receipt.1["receipt"], accepted_miss["receipt"]);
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
        let hidden = get(&backfill).await?;
        assert_eq!(hidden.0, 200);
        assert_eq!(hidden.1["counts_withheld"], true);
        assert_eq!(hidden.1["counts"]["backfill"], json!({}));
        assert_eq!(hidden.1["items"][0], json!({"ordinal":1, "withheld":true}));
        if !hidden.1["items"][0]["detail"].is_null() {
            failures.push((san, "backfill", hidden.0));
        }
        for (name, (status, body)) in [
            ("preview", post("misses/preview", &fresh).await?),
            ("known event", post("misses/preview", &manual).await?),
            ("receipt", get(&receipt).await?),
        ] {
            if status != 409 || body["code"] != "opening_answer_withheld" {
                failures.push((san, name, status));
            }
        }
        let (status, replayed) = post("misses", &command).await?;
        assert_eq!(replayed["delivery"], "replayed");
        assert_eq!(replayed["request_id"], request);
        if !replayed["receipt"].is_null() {
            failures.push((san, "apply replay", status));
        }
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
        assert_eq!(get(&receipt).await?, prior_receipt);
        assert_eq!(get(&backfill).await?, page);
        assert_eq!(
            post("misses", &command).await?.1["receipt"],
            accepted_miss["receipt"]
        );
        server.abort();
        writer.close();
    }
    assert!(
        failures.is_empty(),
        "blind reports returned answers or validated prior caches: {failures:?}"
    );
    Ok(())
}

#[test]
fn retained_book_receipt_protects_earlier_confirmed_moves() -> Result<()> {
    use crate::{opening_book, opening_miss};
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("receipt.sqlite"))?;
    let repertoire = save_main_line(&db)?;
    let dataset = db::dataset(&db)?;
    let game = archive(&db, "Other", "1. e4 e5 2. Nf3 Nc6 3. Bb5 a6")?;
    let (line, learner) = games::book_game(&db, &game)?;
    let mut cache = opening_book::Cache::default();
    let book = cache.current(&db, opening_book::game_revision(&db)?, &|| false)?;
    let opening_book::Decision::Miss { ply, target, .. } = book.evaluate(&line, learner, &|| false)?
        else { panic!("expected first departure") };
    assert_eq!(ply, 4);
    let position = target.position_id.clone();
    let (apply, _) = opening_miss::prepare_book(&db, game.clone(), *target, ply, json!({"ply":ply}))?;
    let receipt = apply.accept(&mut db)?["receipt"].clone();
    let request = receipt["request_id"].as_str().unwrap();
    let masked = [chess::position_id(&chess::position(line.start())?)];
    assert_ne!(masked[0], position);
    let known = serde_json::from_value(json!({
        "dataset":dataset, "position_id":position, "request_id":"12345678-1234-1234-1234-000000000003",
        "source":{"kind":"archived_game","game_id":game,"repertoire_id":repertoire,
            "decision_plies":[4],"report_generation":0,"comparator_version":1,"repertoire_revision":0}
    }))?;
    let tx = db.transaction()?;
    let direct = opening_miss::disclosed_receipt(&tx, &dataset, request, &masked, &|| Ok(()));
    let preview = opening_miss::preview_in(&tx, known, &masked, &|| Ok(()));
    let blocked = [direct, preview].map(|result| result.is_err_and(|e|
        e.is::<crate::opening_disclosure::OpeningAnswerWithheld>()));
    assert_eq!(blocked, [true, true], "first departure confirms the earlier blind reply");
    assert_eq!(opening_miss::disclosed_receipt(&tx, &dataset, request, &[], &|| Ok(()))?["receipt"], receipt);
    let visits = std::cell::Cell::new(0);
    let stop = || {
        visits.set(visits.get() + 1);
        anyhow::ensure!(visits.get() < 3, crate::optional_read::Unavailable);
        Ok(())
    };
    let unrelated = [chess::position_id(&chess::board_at(&line.route(), 5)?)];
    let result = opening_miss::disclosed_receipt(&tx, &dataset, request, &unrelated, &stop);
    assert!(result.is_err_and(|error| error.is::<crate::optional_read::Unavailable>()),
        "a receipt prefix must stop during replay");
    assert_eq!(visits.get(), 3);
    Ok(())
}

#[test]
fn singleton_totals_protect_followed_games_and_correct_plays() -> Result<()> {
    let root = chess::position_id(&chess::position("")?);
    let mut protected = Vec::new();
    for source in [Source::Games, Source::Study] {
        let dir = tempfile::tempdir()?;
        let mut db = db::Database::init(&dir.path().join("singleton.sqlite"))?;
        let scope = Scope {
            dataset: db::dataset(&db)?,
            repertoire: save_main_line(&db)?,
            color: "white".into(),
        };
        if source == Source::Games {
            archive(&db, "Other", "1. e4")?;
            let revision = basis(&db, &scope, source)?;
            let book = PatternBook::capture_for_patterns(&db, &scope.repertoire, &scope.color, &|| false)?;
            let (next, rows) = game_page(&db, &scope, &book, 0, revision.through, "0001-01-01", &|| false)?;
            assert!(publish(&db, &scope, source, &revision, next, "ready", &rows)?);
        } else {
            let now = chrono::Utc::now().timestamp();
            let prompt = start_study(&mut db, &scope, now)?;
            let accepted = study_action(&mut db, &prompt, json!({"kind":"play","movement":"e2e4"}), now)?;
            assert_eq!(accepted["opening"]["feedback"]["rating"], "Good");
            prepare_study_page(&db, &scope, 0)?;
        }
        let tx = db.transaction()?;
        let report = |positions: &[String], provider| super::super::read(&tx, positions, query(&scope, provider, None));
        let settled = report(&[], None)?;
        assert_eq!(settled[source.name()]["evaluated"], 1);
        assert_eq!(settled["rows"], json!([]));
        assert_eq!(report(&["unrelated".into()], None)?, settled);
        if source == Source::Games {
            assert_eq!(report(std::slice::from_ref(&root), Some("chesscom"))?["games"]["evaluated"], 0);
        }
        protected.push(report(std::slice::from_ref(&root), None)
            .is_err_and(|e| e.is::<crate::opening_disclosure::OpeningAnswerWithheld>()));
        assert_eq!(report(&[], None)?, settled);
    }
    assert_eq!(protected, [true, true], "zero misses confirms a singleton answer");
    Ok(())
}
