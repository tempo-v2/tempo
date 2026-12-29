use super::tests::{archive_pgn, study_fixture};
use super::*;
use std::sync::Arc;

#[tokio::test]
async fn backfill_disclosure_checks_retained_verdicts_and_matched_prefixes() -> Result<()> {
    backfill_report(false).await
}

#[tokio::test]
async fn backfill_isolates_invalid_retained_rows() -> Result<()> {
    backfill_report(true).await
}

async fn backfill_report(corrupt: bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("reports.sqlite");
    let mut db = db::Database::init(&path)?;
    let now = Utc::now().timestamp();
    let cards = study_fixture(&mut db, now, 0)?;
    let dataset = db::dataset(&db)?;
    for moves in ["1. e4", "1. e4 c5", "1. e4 e5 2. d4", "1. e4 e5 2. Nf3"] {
        archive_pgn(&db, now, moves)?;
    }
    let pgn =
        "[White \"Peer\"]\n[Black \"Learner\"]\n[Date \"DAY\"]\n[Result \"1-0\"]\n\n1. d4 1-0\n"
            .replace(
                "DAY",
                &crate::learning::day_at(now - 86400)?.replace('-', "."),
            );
    let record = crate::providers::upload_record(std::io::Cursor::new(pgn), 0, "Learner")?
        .unwrap()
        .0
        .unwrap();
    games::accept_game(&db, &record)?;
    db.execute_batch(
        "INSERT INTO book_miss_preparations VALUES('12345678-1234-1234-1234-000000000001');
        UPDATE book_miss_run SET run='12345678-1234-1234-1234-000000000001'",
    )?;
    let saved = run(&db)?.unwrap();
    let mut cache = Cache::default();
    for game in games::archive_page(&db, 0, games::archive_end(&db)?, 8)? {
        let mut item = Item::from_archive(
            &db,
            &saved,
            FUTURE,
            authoring(&db)?,
            &mut cache,
            game,
            &|| false,
        )?;
        if item.ordinal == 1 {
            // The predecessor recorded no match depth.
            item.detail = json!({"origin": item.detail["origin"], "ply": null});
        }
        item.persist(&db, &saved.id, FUTURE)?;
    }
    if corrupt {
        let original: String = db.query_row(
            "SELECT detail FROM book_miss_item WHERE ordinal=3", [], |row| row.get(0),
        )?;
        let mut extra: Value = serde_json::from_str(&original)?;
        extra["unpublished"] = json!({"expected_uci":"e2e4"});
        let mut bad_priority: Value = serde_json::from_str(&original)?;
        bad_priority["priority"] = json!({"goal_id":1,"intent":"recorded","other":true});
        let change = |pointer: &str, value: Value| {
            let mut row: Value = serde_json::from_str(&original).unwrap();
            *row.pointer_mut(pointer).unwrap() = value;
            row.to_string()
        };
        let mut negative: Value = serde_json::from_str(&original)?;
        negative["priority"] = json!({"goal_id":-1,"intent":"recorded"});
        let missing = |key: &str| {
            let mut row: Value = serde_json::from_str(&original).unwrap();
            row.as_object_mut().unwrap().remove(key).unwrap();
            row.to_string()
        };
        let invalid = [
            ("selected_introduction", missing("played_uci")),
            ("selected_introduction", missing("planned_effect")),
            ("selected_introduction", missing("origin")),
            ("selected_introduction", change("/target/color", json!("purple"))),
            ("selected_introduction", change("/target/card_id", json!(""))),
            ("selected_introduction", change("/target/position_id", json!("bad"))),
            ("selected_introduction", change("/target/answer_version", json!("x".repeat(129)))),
            ("selected_introduction", change("/target/expected_uci", json!("a1a1"))),
            ("selected_introduction", change("/played_uci", json!("not a move"))),
            ("again", negative.to_string()),
            ("selected_introduction", change("/origin/source_date", json!("2026-02-31"))),
            ("no_book", r#"{"origin":{"source_date":["unexpected"]}}"#.into()),
            ("no_book", r#"{"origin":{"origin":"archive","other":1}}"#.into()),
            ("selected_introduction", extra.to_string()),
            ("again", bad_priority.to_string()),
            ("followed_book", "{".to_owned()),
            ("followed_book", format!("{:<32769}", r#"{"ply":null}"#)),
            ("followed_book", "null".into()),
            ("followed_book", "[]".into()),
            ("opponent_departure", r#"{"ply":"1"}"#.into()),
            ("opponent_departure", r#"{"ply":1024}"#.into()),
            ("again", r#"{"ply":0}"#.into()),
            ("followed_book", r#"{"matched_plies":null}"#.into()),
            ("opponent_departure", r#"{"ply":null}"#.into()),
            ("again", r#"{"target":null,"ply":1}"#.into()),
            ("no_book", r#"{"target":{"expected_uci":"e2e4"}}"#.into()),
        ];
        let valid: String = db.query_row(
            "SELECT detail FROM book_miss_item WHERE ordinal=5", [], |row| row.get(0),
        )?;
        let at_limit = format!("{valid:<32768}");
        for ordinal in 6..=49 {
            let (result, detail) = invalid.get(ordinal - 6).map_or(
                (
                    "no_book",
                    if ordinal == 32 {
                        at_limit.as_str()
                    } else {
                        valid.as_str()
                    },
                ),
                |(result, detail)| (*result, detail.as_str()),
            );
            db.execute(
                "INSERT INTO book_miss_item(run,cohort,ordinal,game_id,day,result,detail)
                 SELECT run,cohort,?1,game_id,day,?2,?3 FROM book_miss_item WHERE ordinal=5",
                (ordinal, result, detail),
            )?;
        }
    }
    db.execute(
        "INSERT INTO learning VALUES(?1,5,3,?2,?2)",
        (&cards[0], now - 86400),
    )?;
    while !crate::queue_store::seed_batch(&mut db)? {}
    crate::daily_store::prepare_required_test_day(&mut db, now)?;
    let writer = Writer::start(db, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let app = Arc::new(crate::Runtime::new(path, writer.clone(), None));
    let server =
        tokio::spawn(axum::serve(listener, crate::router(dir.path(), port, app)).into_future());
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(4))
        .no_proxy()
        .build()?;
    let base = format!("http://127.0.0.1:{port}/api");
    let get = async || -> Result<Value> {
        Ok(client
            .get(format!("{base}/openings/book-backfill?dataset={dataset}"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    };
    let before = if corrupt { None } else { Some(get().await?) };
    let view: Value = client
        .post(format!("{base}/study/next"))
        .json(&json!({"dataset":dataset,"after":null}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(view["opening"]["role"], "scheduled");
    assert!(view["opening"]["guide"].is_null());
    let hidden = get().await?;
    let check_invalid = |page: &Value| {
        assert_eq!(page["items"].as_array().unwrap().len(), 32);
        assert_eq!(page["next_after"], 32);
        assert_eq!(page["counts_withheld"], true);
        assert_eq!(page["counts"]["future"], json!({"no_book":22}));
        for ordinal in 6..=31 {
            assert_eq!(
                page["items"][ordinal - 1],
                json!({"ordinal":ordinal,"withheld":true})
            );
        }
        for i in [4, 31] {
            assert_eq!(page["items"][i]["result"], "no_book");
        }
    };
    if corrupt {
        check_invalid(&hidden);
        let next: Value = client
            .get(format!(
                "{base}/openings/book-backfill?dataset={dataset}&after=32"
            ))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(next["items"][0]["ordinal"], 33);
        assert!(next["next_after"].is_null());
        assert_eq!(next["counts_withheld"], true);
    }
    let page = before.as_ref().unwrap_or(&hidden);
    let rows = page["items"].as_array().unwrap();
    if !corrupt {
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0]["result"], "followed_book");
        assert_eq!(rows[1]["result"], "opponent_departure");
        assert_eq!(rows[2]["result"], "selected_introduction");
        assert_eq!(rows[3]["result"], "followed_book");
        assert_eq!(rows[4]["result"], "no_book");
    }
    for (i, row) in rows.iter().take(4).enumerate() {
        assert_eq!(
            hidden["items"][i],
            json!({"ordinal": row["ordinal"],"withheld":true})
        );
    }
    assert_eq!(hidden["items"][4], rows[4]);
    assert_eq!(hidden["counts_withheld"], true);
    assert_eq!(
        hidden["counts"]["future"],
        json!({"no_book":if corrupt {22} else {1}})
    );
    for action in ["prepare", "apply"] {
        let header: Value = client
            .post(format!("{base}/openings/book-backfill/{action}"))
            .json(&json!({"dataset":dataset,"run":page["run"]}))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(header["state"], "done");
        assert!(header.get("counts").is_none());
    }
    let game = rows[if corrupt { 4 } else { 0 }]["game_id"]
        .as_str()
        .unwrap();
    client
        .get(format!("{base}/games/archive/{game}?dataset={dataset}"))
        .send()
        .await?
        .error_for_status()?;
    client.post(format!("{base}/study/opening-line"))
        .json(&json!({"dataset":dataset,"run":view["opening"]["run"],"revision":view["opening"]["revision"],
            "action":{"kind":"play","movement":"e2e4"}}))
        .send().await?.error_for_status()?;
    let settled = get().await?;
    if corrupt {
        check_invalid(&settled);
        assert_eq!(settled["items"][0]["result"], "followed_book");
    } else {
        assert_eq!(&settled, page);
    }
    server.abort();
    writer.close();
    Ok(())
}

#[test]
fn backfill_disclosure_bounds_matched_depth_and_lookahead() -> Result<()> {
    use crate::chess;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("reports.sqlite");
    let mut db = db::Database::init(&path)?;
    let now = Utc::now().timestamp();
    study_fixture(&mut db, now, 0)?;
    let dataset = db::dataset(&db)?;
    archive_pgn(&db, now, "1. e4 e5 2. Nf3 Nc6 3. Bc4 Bc5 4. d3")?;
    let archived = games::archive_page(&db, 0, games::archive_end(&db)?, 1)?
        .pop()
        .unwrap();
    let item = Item::from_archive(
        &db,
        &run(&db)?.unwrap(),
        FUTURE,
        authoring(&db)?,
        &mut Cache::default(),
        archived,
        &|| false,
    )?;
    assert_eq!(item.result, "followed_book");
    assert_eq!(item.detail["matched_plies"], 5);
    item.persist(&db, "forward-test", FUTURE)?;
    let blocked: String = db.query_row(
        "SELECT position_id FROM cards WHERE answers=json_array('f1c4')",
        [],
        |row| row.get(0),
    )?;
    let route = chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Bc4 Bc5 *")?.main;
    let after = chess::position_id(&chess::board_at(&route, 6)?);
    let read = db::Database::read(&path)?;
    let visits = std::cell::Cell::new(0);
    let cancelled = status(
        &read.unchecked_transaction()?,
        StatusQuery { dataset: dataset.clone(), after: 0 },
        std::slice::from_ref(&after),
        &|| {
            visits.set(visits.get() + 1);
            anyhow::ensure!(visits.get() < 4, crate::optional_read::Unavailable);
            Ok(())
        },
    );
    assert!(cancelled.is_err_and(|error| error.is::<crate::optional_read::Unavailable>()),
        "backfill must interrupt prefix replay before returning any page");
    assert_eq!(visits.get(), 4);
    let read = db::Database::read(&path)?;
    read.authorizer(Some(|event: AuthContext<'_>| match event.action {
        AuthAction::Read {
            table_name: "games",
            column_name: "id" | "game_ir",
            ..
        } => Authorization::Allow,
        AuthAction::Read {
            table_name: "games" | "cards" | "learning" | "openings" | "jobs",
            ..
        } => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    let get = |position, after| {
        status(
            &read.unchecked_transaction()?,
            StatusQuery {
                dataset: dataset.clone(),
                after,
            },
            &[position],
            &|| Ok(()),
        )
    };
    let safe = get(after.clone(), 0)?;
    assert_eq!(safe["counts"]["future"]["followed_book"], 1);
    assert_eq!(safe["items"][0]["game_id"], item.game_id);
    assert_eq!(get(blocked, 0)?["items"][0]["withheld"], true);
    for ordinal in 2..=33 {
        db.execute(
            "INSERT INTO book_miss_item(run,cohort,ordinal,game_id,day,result,detail)
          VALUES('forward-test','future',?1,?2,'2026-12-01','followed_book',?3)",
            (
                ordinal,
                &item.game_id,
                if ordinal == 33 {
                    json!({"origin":item.detail["origin"], "ply":null}).to_string()
                } else {
                    item.detail.to_string()
                },
            ),
        )?;
    }
    let first = get(after.clone(), 0)?;
    assert_eq!(first["next_after"], 32);
    assert_eq!(first["counts_withheld"], true);
    assert_eq!(first["items"].as_array().unwrap().len(), 32);
    let last = get(after, 32)?;
    assert_eq!(last["items"][0]["withheld"], true);
    assert!(last["next_after"].is_null());
    assert_eq!(read.total_changes(), 0);
    Ok(())
}
