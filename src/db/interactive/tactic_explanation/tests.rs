use super::*;
use crate::{
    db::Database,
    full_line::{self, Branch, PublishedExercise},
    review,
    study::{AnswerAction, AnswerIntentV1},
};
use rusqlite::Connection;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use serde_json::Value;
use std::{path::Path, sync::Arc, time::Duration};

// Inspect the correction read in isolation from Study disclosure authorization.
fn capture(db: &mut Connection, kind: Kind, id: i64, address: &Address) -> Result<Option<Miss>> {
    super::capture(&db.transaction()?, kind, id, address)
}

fn limited(path: &Path) -> Result<Connection> {
    let reader = Database::read_with_busy_timeout(path, Duration::ZERO)?;
    Ok(restrict(reader))
}

fn restrict(reader: Connection) -> Connection {
    reader.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::Read {
            table_name,
            column_name,
            ..
        } => match (table_name, column_name) {
            ("metadata", "dataset")
            | ("study", "singleton" | "active")
            | ("attempts", "id" | "result" | "submission" | "assessment_kind")
            | ("lichess_plays", "id" | "review" | "mode" | "ply" | "result")
            | ("lichess_moves", "play" | "step" | "action")
            | ("tactic_correction", "kind" | "activity" | "fen" | "moves" | "total") => {
                Authorization::Allow
            }
            _ => {
                eprintln!("Undeclared read {table_name}.{column_name}");
                Authorization::Deny
            }
        },
        AuthAction::Insert { .. } | AuthAction::Delete { .. } | AuthAction::Update { .. } => {
            Authorization::Deny
        }
        _ => Authorization::Allow,
    }));
    reader
}

fn issue(db: &Connection) -> Result<i64> {
    db.execute(r#"INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES('t','tactic',CAST(x'ff' AS TEXT),'white','6k1/5ppp/8/8/8/8/8/R3R1K1 w - - 0 1','t','["a1a8"]')"#,[])?;
    study_store::issue(db, Some(("t", "tactic")))?;
    Ok(study_store::state(db)?.unwrap())
}

#[test]
fn only_disclosed_decisions_read_immutable_corrections() -> Result<()> {
    let retained = tempfile::tempdir()?;
    let path = retained.path().join("retained");
    let prior = Database::predecessor(&path, 108)?;
    let attempt = issue(&prior)?;
    let address = Address {
        dataset: db::dataset(&prior)?,
        miss_ply: 0,
    };
    let receipt = r#"{"rating":"Again","answers":["a1a8"]}"#;
    prior.execute(
        "UPDATE attempts SET result=?1,submission=?2 WHERE id=?3",
        (receipt, r#""a1a2""#, attempt),
    )?;
    drop(prior);
    Database::migrate_games(&path)?;
    let mut migrated = limited(&path)?;
    let original = capture(&mut migrated, Kind::StudyAnswer, attempt, &address)?.unwrap();
    assert_eq!(original.attempted.as_deref(), Some("a1a2"));
    assert_eq!(original.route.moves, ["a1a8"]);
    assert_eq!(
        migrated.query_row("SELECT result FROM attempts WHERE id=?1", [attempt], |r| {
            r.get::<_, String>(0)
        })?,
        receipt
    );
    assert_eq!(migrated.total_changes(), 0);

    for played in [Some("a1a8"), Some("a1a2"), None] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("db");
        let mut db = Database::init(&path)?;
        let address = Address {
            dataset: db::dataset(&db)?,
            miss_ply: 0,
        };
        let attempt = issue(&db)?;
        let mut reader = limited(&path)?;
        let get = |reader: &mut Connection| capture(reader, Kind::StudyAnswer, attempt, &address);
        assert!(get(&mut reader)?.is_none());
        let input = || AnswerIntentV1 {
            dataset: address.dataset.clone(),
            attempt,
            action: played.map_or(AnswerAction::Reveal, |s| AnswerAction::Play(s.into())),
        };
        let accepted = serde_json::to_value(review::answer(&mut db, input())?)?;
        let writes = db.total_changes();
        assert_eq!(
            accepted,
            serde_json::to_value(review::answer(&mut db, input())?)?
        );
        assert_eq!(writes, db.total_changes());
        if played == Some("a1a8") {
            assert!(get(&mut reader)?.is_none());
            continue;
        }
        db.execute_batch(
            "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<10000)
            INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
            SELECT 'other'||x,'tactic','','white','poison','other'||x,'[]' FROM n;
            UPDATE cards SET fen='poison', answers='invalid' WHERE id='t';",
        )?;
        reader.progress_handler(2000, Some(|| true));
        let miss = get(&mut reader)?.unwrap();
        assert_eq!(miss.attempted.as_deref(), played);
        assert_eq!(miss.route.moves, ["a1a8"]);
        assert!(miss.route.fen.starts_with("6k1/"));
        review::complete_test_correction(&mut db, &address.dataset, attempt)?;
        assert_eq!(get(&mut reader)?.unwrap().route.fen, miss.route.fen);
        assert_eq!(reader.total_changes(), 0);
        // A view can return identical values while adding a forbidden
        // Catalog query. Only the temporary reader sees this view.
        let probe = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
        probe.execute_batch(
            "CREATE TEMP VIEW tactic_correction AS
            SELECT kind,activity,fen,moves,total FROM main.tactic_correction
            WHERE EXISTS (SELECT 1 FROM main.cards WHERE id='t');",
        )?;
        let error = get(&mut restrict(probe))
            .err()
            .expect("undeclared read must fail");
        assert!(
            error.to_string().contains("cards") && error.to_string().contains("prohibited"),
            "{error}"
        );
        assert_eq!(get(&mut reader)?.unwrap().route.fen, miss.route.fen);
        db.execute("UPDATE study SET active=NULL", [])?;
        assert!(get(&mut reader)?.is_none());
        assert_eq!(reader.total_changes(), 0);
    }
    Ok(())
}

#[test]
fn later_miss_uses_the_accepted_branch_across_sources() -> Result<()> {
    for namespace in ["captured", "game", "pack", "another-source"] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("db");
        let mut db = Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        let branches = ["c5f2 e8d8 f2f8", "c5f5 e8d8 f5d7"].map(|s| Branch {
            moves: s.split_whitespace().map(str::to_owned).collect(),
            endings: vec![],
            checkmate_finish: true,
        });
        let route = chess::Route {
            fen: "4k3/8/3K4/2Q5/8/8/8/8 w - - 0 1".into(),
            moves: branches[0].moves.clone(),
        };
        let exercise = if namespace == "pack" {
            PublishedExercise::from_legacy_pack("abcde".into(), "v".into(), route)?
        } else {
            PublishedExercise::from_source(namespace, "a", "v".into(), route)?
        }
        .with_branches(branches.to_vec())?;
        let tx = db.transaction()?;
        full_line_store::publish(&tx, &exercise)?;
        let play = full_line_store::start_practice(
            &tx,
            "01234567890123456789012345678901",
            exercise.key(),
            "v",
            "v",
        )?
        .play;
        tx.commit()?;
        let mut reader = limited(&path)?;
        let get = |reader: &mut Connection, kind, miss_ply| {
            capture(
                reader,
                kind,
                play,
                &Address {
                    dataset: dataset.clone(),
                    miss_ply,
                },
            )
        };
        for (step, played) in [(0, "c5f5"), (2, "f5f4")] {
            assert!(get(&mut reader, Kind::TacticsPlay, step)?.is_none());
            review::move_full_line(
                &mut db,
                full_line::Move {
                    dataset: dataset.clone(),
                    play,
                    step: step as i64,
                    played: Some(played.into()),
                },
                review::FullLineSurface::Tactics {
                    first_card: |_| panic!("unexpected enrollment"),
                },
            )?;
        }
        assert!(get(&mut reader, Kind::StudyPlay, 2)?.is_none());
        assert!(get(&mut reader, Kind::TacticsPlay, 0)?.is_none());
        let miss = get(&mut reader, Kind::TacticsPlay, 2)?.unwrap();
        assert_eq!(miss.route.moves, ["f5d7"]);
        assert_eq!(miss.attempted.as_deref(), Some("f5f4"));
        assert!(miss.route.fen.starts_with("3k4/8/3K4/5Q2/"));
        if namespace == "game" {
            let tx = db.transaction()?;
            let card = full_line_store::register_card(&tx, &exercise, "Unauthoritative")?;
            tx.commit()?;
            study_store::issue(&db, Some((&card, "tactic")))?;
            let attempt = study_store::state(&db)?.unwrap();
            let active = full_line_store::for_review(&db, attempt)?.unwrap();
            review::move_full_line(
                &mut db,
                full_line::Move {
                    dataset: dataset.clone(),
                    play: active,
                    step: 0,
                    played: None,
                },
                review::FullLineSurface::Study,
            )?;
            let address = Address {
                dataset: dataset.clone(),
                miss_ply: 0,
            };
            let reveal = capture(&mut reader, Kind::StudyPlay, active, &address)?.unwrap();
            assert_eq!(reveal.route.moves[0], "c5f2");
            assert_eq!(reveal.attempted, None);
            assert!(capture(&mut reader, Kind::StudyAnswer, attempt, &address)?.is_none());
            assert!(capture(&mut reader, Kind::TacticsPlay, active, &address)?.is_none());
        }
        assert_eq!(reader.total_changes(), 0);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn optional_delivery_never_gates_answer_or_correction() -> Result<()> {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    async fn get<S>(mut service: S, url: String) -> Result<(StatusCode, Value)>
    where
        S: axum::ServiceExt<
                axum::extract::Request,
                Response = axum::response::Response,
                Error = std::convert::Infallible,
            >,
    {
        let response = service
            .call(
                Request::builder()
                    .uri(url)
                    .header("host", "127.0.0.1:0")
                    .body(Body::empty())?,
            )
            .await?;
        let status = response.status();
        if status.is_success() {
            assert_eq!(response.headers()["cache-control"], "no-store");
        }
        Ok((
            status,
            serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 16384).await?)?,
        ))
    }
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("db");
    let mut db = Database::init(&path)?;
    let dataset = db::dataset(&db)?;
    let mut plays = Vec::new();
    for (name, fen, answer) in [
        ("matching", "6k1/5ppp/8/8/8/8/8/R3R1K1 w - - 0 1", "a1a8"),
        ("other", "6k1/5ppp/8/8/8/8/8/1R2R1K1 w - - 0 1", "b1b8"),
    ] {
        let route = chess::Route {
            fen: fen.into(),
            moves: vec![answer.into()],
        };
        let exercise = PublishedExercise::from_source("game", name, "v".into(), route)?;
        let tx = db.transaction()?;
        full_line_store::publish(&tx, &exercise)?;
        let play = full_line_store::start_practice(
            &tx,
            &format!("{:032}", plays.len()),
            exercise.key(),
            "v",
            "v",
        )?
        .play;
        tx.commit()?;
        review::move_full_line(
            &mut db,
            full_line::Move {
                dataset: dataset.clone(),
                play,
                step: 0,
                played: None,
            },
            review::FullLineSurface::Tactics {
                first_card: |_| panic!("unexpected enrollment"),
            },
        )?;
        plays.push(format!(
            "/api/tactics/explanations/tactics-play/{play}?dataset={dataset}&miss_ply=0"
        ));
    }
    let attempt = issue(&db)?;
    let writer = crate::writer::Writer::start(Database::init(&path)?, None)?;
    let routes = crate::router(
        dir.path(),
        0,
        Arc::new(crate::Runtime::new(path.clone(), writer, None)),
    );
    let url = |id: &str| {
        format!("/api/tactics/explanations/study-answer/{attempt}?dataset={id}&miss_ply=0")
    };
    {
        let _slot = optional_read::optional_read_fixture().await?;
        let writes = db.total_changes();
        let (status, hidden) = get(routes.clone(), plays[0].clone()).await?;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(hidden["code"], "opening_answer_withheld");
        assert!(!hidden.to_string().contains("a1a8"));
        let (status, other) = get(routes.clone(), plays[1].clone()).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(other["lesson"]["moves"][0], "b1b8");
        assert_eq!(writes, db.total_changes());
    }
    let held = optional_read::hold_optional_projections(&path).await?;
    review::answer(
        &mut db,
        AnswerIntentV1 {
            dataset: dataset.clone(),
            attempt,
            action: AnswerAction::Play("a1a2".into()),
        },
    )?;
    assert_eq!(
        get(routes.clone(), url(&dataset)).await?.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    review::complete_test_correction(&mut db, &dataset, attempt)?;
    drop(held);
    let _slot = optional_read::optional_read_fixture().await?;
    assert_eq!(
        get(routes.clone(), url("old")).await?.0,
        StatusCode::CONFLICT
    );
    let (status, restored) = get(routes.clone(), plays[0].clone()).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(restored["lesson"]["moves"][0], "a1a8");
    let (status, value) = get(routes.clone(), url(&dataset)).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value["lesson"]["pattern"]["kind"], "mate");
    assert_eq!(value["lesson"]["contrast"]["tried"], "a1a2");
    assert_eq!(value["lesson"]["moves"][0], "a1a8");

    // A one-move correction still explains alternative replies. It must
    // never grow the issued answer or depend on a readable puzzle title.
    db.execute(
        r#"INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
        VALUES('fork','tactic',CAST(x'ff' AS TEXT),'white',
        'rnbqkbnr/pppp2pp/8/4p3/8/2N1p3/PPPP1PPP/R1BQKBNR w KQkq - 0 1','fork','["d1h5"]')"#,
        [],
    )?;
    study_store::issue(&db, Some(("fork", "tactic")))?;
    let fork = study_store::state(&db)?.unwrap();
    let path =
        format!("/api/tactics/explanations/study-answer/{fork}?dataset={dataset}&miss_ply=0");
    assert!(get(routes.clone(), path.clone()).await?.1.is_null());
    review::answer(
        &mut db,
        AnswerIntentV1 {
            dataset: dataset.clone(),
            attempt: fork,
            action: AnswerAction::Play("d1e2".into()),
        },
    )?;
    let (status, answer) = get(routes.clone(), path.clone()).await?;
    assert_eq!(status, StatusCode::OK);
    let lesson = &answer["lesson"];
    assert_eq!(lesson["pattern"]["kind"], "fork");
    assert_eq!(lesson["moves"].as_array().unwrap().len(), 1);
    let replies = lesson["frames"][1]["replies"].as_array().unwrap();
    assert_eq!(replies.len(), 2);
    assert!(
        replies
            .iter()
            .any(|r| r["reply"] == "g7g6" && r["extra_target"] == "h8")
    );
    assert!(
        replies
            .iter()
            .any(|r| r["reply"] == "e8e7" && r["forced"] == "e7f7")
    );
    assert_eq!(get(routes, path).await?.1, answer);
    review::complete_test_correction(&mut db, &dataset, fork)?;
    Ok(())
}

async fn variant(
    fen: &str,
    answer: &str,
    attempted: Option<&str>,
    prefix: &[&str],
    reply: &str,
    exposed: Option<(&str, &str)>,
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("variant");
    let mut db = Database::init(&path)?;
    let dataset = db::dataset(&db)?;
    let exercise = PublishedExercise::from_source(
        "game",
        "variant",
        "v".into(),
        chess::Route {
            fen: fen.into(),
            moves: vec![answer.into()],
        },
    )?;
    let tx = db.transaction()?;
    full_line_store::publish(&tx, &exercise)?;
    let play = full_line_store::start_practice(
        &tx,
        "01234567890123456789012345678901",
        exercise.key(),
        "v",
        "v",
    )?
    .play;
    tx.commit()?;
    review::move_full_line(
        &mut db,
        full_line::Move {
            dataset: dataset.clone(),
            play,
            step: 0,
            played: attempted.map(str::to_owned),
        },
        review::FullLineSurface::Tactics {
            first_card: |_| panic!("unexpected enrollment"),
        },
    )?;
    let _slot = optional_read::optional_read_fixture().await?;
    let read = || {
        query(path.clone()).execute(
            Kind::TacticsPlay,
            play,
            Address {
                dataset: dataset.clone(),
                miss_ply: 0,
            },
        )
    };
    let initial = read().await?;
    let view: Value = serde_json::from_slice(&initial)?;
    if let Some((pointer, expected)) = exposed {
        assert_eq!(view.pointer(pointer), Some(&Value::from(expected)), "{view}");
    } else {
        assert_eq!(view, Value::Null);
    }
    let branch = chess::Route {
        fen: fen.into(),
        moves: prefix.iter().copied().map(str::to_owned).collect(),
    };
    let blind = chess::fen(&chess::board_at(&branch, prefix.len())?);
    db.execute(
        "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
        VALUES('blind','tactic','Blind',?1,?2,'blind',?3)",
        (
            if prefix.len() % 2 == 1 {
                "black"
            } else {
                "white"
            },
            blind,
            serde_json::to_string(&[reply])?,
        ),
    )?;
    study_store::issue(&db, Some(("blind", "tactic")))?;
    let attempt = study_store::state(&db)?.unwrap();
    if exposed.is_none() {
        assert_eq!(read().await?, initial);
        return Ok(());
    }
    let hidden = read().await.expect_err("variant revealed a blind move");
    assert!(
        hidden.is::<crate::study_disclosure::OpeningAnswerWithheld>(),
        "{hidden}"
    );
    review::answer(
        &mut db,
        AnswerIntentV1 {
            dataset: dataset.clone(),
            attempt,
            action: AnswerAction::Play(reply.into()),
        },
    )?;
    assert_eq!(read().await?, initial);
    Ok(())
}

#[tokio::test]
async fn trial_defense_respects_blind_study() -> Result<()> {
    variant(
        "6k1/5ppp/8/8/8/8/8/R3R1K1 w - - 0 1",
        "a1a8",
        Some("a1a2"),
        &["a1a2"],
        "f7f6",
        Some(("/lesson/contrast/defense", "f7f6")),
    )
    .await
}

#[tokio::test]
async fn winning_exchange_respects_blind_study() -> Result<()> {
    variant(
        "6k1/8/4p3/3r4/5N2/8/8/6K1 w - - 0 1",
        "f4d5",
        None,
        &["f4d5"],
        "e6d5",
        Some(("/lesson/pattern/sequence/1", "e6d5")),
    )
    .await
}

#[tokio::test]
async fn cheaper_exchange_respects_blind_study() -> Result<()> {
    variant(
        "6k1/p7/4p3/3r4/5N2/8/8/3R2K1 w - - 0 1",
        "f4d5",
        Some("d1d5"),
        &["d1d5", "e6d5"],
        "f4d5",
        Some(("/lesson/contrast/sequence/2", "f4d5")),
    )
    .await
}

#[tokio::test]
async fn final_king_flight_respects_blind_study() -> Result<()> {
    variant(
        "3k4/8/3K4/2Q5/8/8/8/8 w - - 0 1",
        "c5d5",
        None,
        &["c5d5"],
        "d8c8",
        Some(("/lesson/frames/1/net/flights/0", "c8")),
    )
    .await
}

#[tokio::test]
async fn empty_lesson_respects_blind_study() -> Result<()> {
    variant(
        "6k1/8/8/3r4/5N2/8/8/6K1 w - - 0 1",
        "f4d5",
        None,
        &[],
        "f4d5",
        None,
    )
    .await
}

#[tokio::test]
async fn alternative_check_replies_respect_blind_study() -> Result<()> {
    let start = "rnbqkbnr/pppp2pp/8/4p3/8/2N1p3/PPPP1PPP/R1BQKBNR w KQkq - 0 1";
    for (prefix, reply) in [
        (vec!["d1h5"], "e8e7"),
        (vec!["d1h5", "e8e7"], "h5e5"),
        (vec!["d1h5", "e8e7", "h5e5"], "e7f7"),
    ] {
        variant(start, "d1h5", Some("d1e2"), &prefix, reply, Some(("/lesson/moves/0","d1h5"))).await?;
    }
    Ok(())
}
