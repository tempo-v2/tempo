use crate::{
    capture_publication::test_support::fixture_evidence,
    chess,
    db::{self, Database},
    full_line, games,
    tactic_qualification::Evidence,
    tactic_worker_protocol::{
        self as wire, Failure, FindingKind, Request, SubmitReply, Work,
    },
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use tokio::{
    net::{TcpListener, UnixStream},
    sync::oneshot,
    time::{Instant, sleep, timeout},
};

struct Example {
    label: &'static str,
    fen: &'static str,
    missed: &'static str,
    played_san: &'static str,
}

const EXAMPLES: [Example; 4] = [
    Example {
        label: "Skewer",
        fen: "4q3/8/8/4k3/8/8/8/R6K w - - 0 1",
        missed: "a1e1",
        played_san: "Ra2",
    },
    Example {
        label: "Pin",
        fen: "4k3/8/8/4n3/8/8/8/R6K w - - 0 1",
        missed: "a1e1",
        played_san: "Ra2",
    },
    Example {
        label: "Discovered attack",
        fen: "8/q7/8/8/8/3k4/N7/R1K5 w - - 0 1",
        missed: "a2b4",
        played_san: "Kd1",
    },
    Example {
        label: "Discovered check",
        fen: "k7/4b3/8/8/1q6/8/N7/R6K w - - 0 1",
        missed: "a2b4",
        played_san: "Nc3+",
    },
];

impl Example {
    fn pgn(&self, opponent: &str, day: &str) -> String {
        format!(
            "[White \"Learner\"]\n[Black \"{opponent}\"]\n[UTCDate \"{day}\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{}\"]\n\n1. {} 1/2-1/2\n\n",
            self.fen, self.played_san
        )
    }
}

async fn post(request: impl Fn() -> reqwest::RequestBuilder) -> Result<Vec<u8>> {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let response = request().send().await?;
        let status = response.status();
        let body = response.bytes().await?;
        if status.is_success() {
            return Ok(body.to_vec());
        }
        if status != reqwest::StatusCode::SERVICE_UNAVAILABLE || Instant::now() >= deadline {
            bail!("{status}: {}", String::from_utf8_lossy(&body));
        }
        sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_for_job(db: &Connection, parent: i64) -> Result<()> {
    let mut jobs = Vec::new();
    timeout(Duration::from_secs(15), async {
        let mut status =
            db.prepare("SELECT operation,status,error FROM jobs WHERE id=?1 OR parent_id=?1")?;
        loop {
            let rows = status.query_map([parent], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })?;
            jobs = rows.collect::<rusqlite::Result<Vec<_>>>()?;
            ensure!(
                !jobs.iter().any(|(_, status, _)| status == "failed"),
                "Games job {parent} failed: {jobs:?}"
            );
            if !jobs.is_empty() && jobs.iter().all(|(_, status, _)| status == "done") {
                return Ok(());
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .with_context(|| format!("Games job {parent} did not finish: {jobs:?}"))?
}

async fn deliver(path: &Path, request: &Request) -> Result<Value> {
    timeout(Duration::from_secs(3), async {
        let mut socket = UnixStream::connect(path).await?;
        wire::send(&mut socket, request).await?;
        Ok(wire::read(&mut socket).await?)
    })
    .await
    .context("Tactic worker delivery timed out")?
}

async fn qualify(path: &Path, work: Work, offered: &Value, example: &Example) -> Result<()> {
    let evidence = if let Some(root) = offered["root"].as_str() {
        let Evidence::Evaluated { engine, depth, mut lines } = fixture_evidence(&work, example.missed)?
            else { unreachable!() };
        lines.retain(|line| line.first_move == root);
        serde_json::to_value(Evidence::Evaluated { engine, depth, lines })?
    } else {
        offered["evidence"].clone()
    };
    let request = Request::Submit { work, evidence, followups: Vec::new() };
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let reply = deliver(path, &request).await?;
        match serde_json::from_value(reply.clone())? {
            SubmitReply::Ok { .. } => {
                ensure!(deliver(path, &request).await? == reply, "Worker verdict changed on exact retry");
                return Ok(());
            }
            SubmitReply::QueueDeferred
            | SubmitReply::Retry {
                error: Failure::Busy | Failure::Timeout,
            } if Instant::now() < deadline => sleep(Duration::from_millis(25)).await,
            _ => bail!("Tactic qualification for {}: {reply}", example.label),
        }
    }
}

#[tokio::test]
async fn imported_line_motifs_publish_and_issue_through_real_workers() -> Result<()> {
    let _study_admission = db::interactive::study::CURRENT_STUDY_TEST.lock().await;
    let folder = tempfile::Builder::new()
        .prefix("tempo-lines-")
        .tempdir_in("/tmp")?;
    let database = folder.path().join("db");
    let yesterday = chrono::Utc::now()
        .date_naive()
        .pred_opt()
        .context("fixture date")?;
    let day = yesterday.format("%Y.%m.%d").to_string();
    let retained_pgn = EXAMPLES[0].pgn("Retained game", &day);
    let retained = games::archive_game(
        chess::parse_pgn(&retained_pgn, false, 1)?.remove(0)?,
        "Learner",
    )?;
    let predecessor = Database::predecessor(&database, db::OPENING_CORRECTION_SCHEMA)?;
    games::accept_game(&predecessor, &retained)?;
    let dataset = db::dataset(&predecessor)?;
    predecessor.execute_batch(
        "INSERT INTO opening_correction_route VALUES(42,17,12,'[]');
         INSERT INTO game_tactic_feedback(card,fen,best,version,played,depth,scores,targets,arrows)
         VALUES('archived-feedback','retained-fen','retained-root','issued','played',10,'[]','[]',NULL);",
    )?;
    drop(predecessor);
    Database::migrate_games(&database)?;

    {
        let migrated = Database::read(&database)?;
        ensure!(Database::version(&migrated)? == db::SCHEMA);
        let old_feedback: u8 = migrated.query_row(
            "SELECT depth FROM game_tactic_feedback WHERE card='archived-feedback' AND version='issued'",
            [], |r| r.get(0),
        )?;
        ensure!(old_feedback == 10, "The predecessor's depth-10 feedback changed");
        let old_correction: (i64, i64, String) = migrated.query_row(
            "SELECT authoring,retry_after,replies FROM opening_correction_route WHERE goal=42",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        ensure!(old_correction == (17, 12, "[]".to_owned()), "The schema-91 correction projection changed");
    }

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let (stop, stopping) = oneshot::channel();
    let server = tokio::spawn(crate::serve_on(
        database.clone(),
        listener,
        None,
        false,
        async {
            let _ = stopping.await;
        },
        crate::start_study_preparation,
    ));
    let run = async {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()?;
        let pgn: String = EXAMPLES
            .iter()
            .map(|example| example.pgn(example.label, &day))
            .collect();
        let upload = json!({
            "dataset": dataset,
            "request": "4cdb93d1-ff15-4e4f-a674-67bf18bcf0f3",
            "username": "Learner",
            "pgn": pgn,
        });
        let upload_request = || http.post(format!("{origin}/api/games/uploads")).json(&upload);
        let upload_response = post(upload_request).await?;
        let receipt: Value = serde_json::from_slice(&upload_response)?;
        let parent = receipt["id"].as_i64().context("upload id")?;
        let db = Database::read(&database)?;
        wait_for_job(&db, parent).await?;
        ensure!(post(upload_request).await? == upload_response, "Upload receipt changed");

        let findings = |is_retained| db.query_row(
            "SELECT count(*) FROM simple_game_tactic_work WHERE (game_id=?1)=?2 AND collection_detector_revision IS NULL",
            (&retained.game.id, is_retained),
            |row| row.get::<_, usize>(0),
        );
        let new_findings = findings(false)?;
        ensure!(new_findings >= EXAMPLES.len(), "New imports lost detector findings");
        ensure!(findings(true)? == 0, "Retained game was scanned automatically");
        let scan = async || -> Result<()> {
            let body = post(|| http.post(format!("{origin}/api/games/jobs"))
                .json(&json!({"provider": "archive", "operation": "scan"}))).await?;
            let receipt: Value = serde_json::from_slice(&body)?;
            wait_for_job(&db, receipt["id"].as_i64().context("archive scan id")?).await
        };
        scan().await?;
        ensure!(findings(false)? == new_findings, "Archive scan duplicated new findings");
        let retained_findings = findings(true)?;
        ensure!(retained_findings > 0, "Manual scan missed the retained game");

        let status = || http.get(format!("{origin}/api/games/tactic-scan-status?dataset={dataset}"));
        let before_qualification: Value = status().send().await?.error_for_status()?.json().await?;
        ensure!(before_qualification["scan"] == "scanned", "Current candidate scan did not finish");
        ensure!(before_qualification["qualification_pending"] == true, "Unfinished candidates appeared settled");

        let socket = wire::socket_path(&database);
        let mut delivered = 0;
        let mut committed = 0;
        loop {
            let next = deliver(&socket, &Request::NextShared).await?;
            ensure!(next["status"] == "ok", "Worker offer: {next}");
            let Some(work) = serde_json::from_value::<Option<Work>>(next["work"].clone())? else {
                break;
            };
            let example = EXAMPLES.iter()
                .find(|example| example.fen == work.fen)
                .context("Fixture for worker offer")?;
            delivered += 1;
            ensure!(matches!(work.kind, FindingKind::Simple { .. }), "Unexpected legacy worker offer");
            ensure!(delivered <= 1024, "Too many offers for five positions");
            ensure!(work.ply == 0, "The learner has only one turn in each game");
            qualify(&socket, work, &next, example).await?;
            committed = db.query_row("SELECT count(*) FROM simple_game_tactic_work WHERE outcome IS NOT NULL AND collection_detector_revision IS NULL",
                [], |r| r.get::<_, usize>(0))?;
        }
        ensure!(committed == new_findings + retained_findings, "Missing completed occurrence verdicts");
        let qualified: Value = status().send().await?.error_for_status()?.json().await?;
        ensure!(qualified["qualification_pending"] == false, "Saved verdicts still appeared pending");
        let review: Value = http.get(format!("{origin}/api/games/missed-tactics?dataset={dataset}"))
            .send().await?.error_for_status()?.json().await?;
        ensure!(review["rows"].as_array().is_some_and(|rows| rows.len() == committed),
            "Missed tactics review omitted findings: {review}");

        let stored = || -> Result<Vec<(String, usize, String)>> {
            let mut query = db.prepare("SELECT game_id,game_ply,name FROM tactics ORDER BY game_id,game_ply")?;
            let rows = query.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        };
        let lessons = stored()?;
        ensure!(lessons.len() == EXAMPLES.len() + 1, "Expected one lesson per game: {lessons:?}");
        ensure!(lessons.windows(2).all(|pair| pair[0].0 != pair[1].0), "Duplicate game lesson: {lessons:?}");
        for example in &EXAMPLES {
            let count = lessons.iter().filter(|(_, ply, label)| *ply == 0 && label == example.label).count();
            let expected = if example.label == EXAMPLES[0].label { 2 } else { 1 };
            ensure!(count == expected, "Unexpected {} lessons: {lessons:?}", example.label);
        }
        scan().await?;
        ensure!(stored()? == lessons, "Rescan changed accepted lessons");
        ensure!(findings(false)? == new_findings && findings(true)? == retained_findings, "Rescan changed findings");

        let mut after = None;
        for _ in 0..lessons.len() {
            let next = json!({"dataset":dataset,"after":after});
            let body = post(|| http.post(format!("{origin}/api/study/next?source=games")).json(&next)).await?;
            let issued: Value = serde_json::from_slice(&body)?;
            ensure!(issued["activity_mode"] == "full_line", "Study did not issue a full line: {issued}");
            let attempt = issued["attempt"].as_i64().context("Study attempt")?;
            after = Some(attempt);
            let mut puzzle: crate::study::FullLineView = serde_json::from_value(issued["puzzle"].clone())?;
            ensure!(puzzle.solution.is_none(), "Blind Study disclosed the solution");
            let saved: String = db.query_row(
                "SELECT v.moves FROM lichess_plays p JOIN lichess_versions v USING (puzzle,version) WHERE p.id=?1",
                [puzzle.play], |row| row.get(0),
            )?;
            let route: Vec<String> = serde_json::from_str(&saved)?;
            let example = EXAMPLES.iter().find(|example| example.fen == puzzle.fen).context("Issued fixture")?;
            ensure!(route.first().is_some_and(|root| root == example.missed), "Issued root differs for {}", example.label);
            let schedule = || db.query_row(
                "SELECT l.stability,l.difficulty,l.last_at,l.due_at
                 FROM learning l JOIN attempts a ON a.card_id=l.card_id WHERE a.id=?1",
                [attempt],
                |r| Ok((r.get::<_, f64>(0)?, r.get::<_, f64>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?)),
            ).optional();
            for (step, movement) in route.iter().enumerate().step_by(2) {
                ensure!(puzzle.step == step as i64, "Study did not advance the issued line");
                let command = full_line::Move {
                    dataset: dataset.clone(),
                    play: puzzle.play,
                    step: puzzle.step,
                    played: Some(movement.clone()),
                };
                let move_request = || http.post(format!("{origin}/api/study/puzzle-move")).json(&command);
                let accepted = post(move_request).await?;
                let accepted_schedule = schedule()?;
                ensure!(post(move_request).await? == accepted, "Study receipt changed on exact retry");
                ensure!(schedule()? == accepted_schedule, "Receipt replay changed Learning");
                puzzle = serde_json::from_slice(&accepted)?;
            }
            ensure!(serde_json::to_value(&puzzle)?["result"]["rating"] == "Good", "Study did not accept the certified line");
            ensure!(puzzle.solution.context("Disclosed Study solution")?.moves == route, "Study changed the accepted route");
        }
        let grades: usize = db.query_row("SELECT count(*) FROM attempts WHERE result IS NOT NULL", [], |row| row.get(0))?;
        ensure!(grades == lessons.len(), "Expected one grade per game lesson");
        Ok::<_, anyhow::Error>(())
    }.await;
    let _ = stop.send(());
    let stopped = timeout(Duration::from_secs(10), server).await;
    run?;
    stopped??
}

#[tokio::test]
async fn archive_rescan_keeps_issued_capture_feedback_and_settles_the_new_verdict() -> Result<()> {
    use crate::{
        capture_publication::{self, test_support::test_deadline},
        game_tactic_feedback, review, scanner, study::{AnswerAction, AnswerIntentV1},
        study_store,
    };

    let _study_admission = db::interactive::study::CURRENT_STUDY_TEST.lock().await;
    let folder = tempfile::Builder::new().prefix("tempo-cap-").tempdir_in("/tmp")?;
    let database = folder.path().join("db");
    let example = Example {
        label: "Hanging piece",
        fen: "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1",
        missed: "a1a5",
        played_san: "Ke2",
    };
    let played = "e1e2";
    let day = crate::learning::day_at(chrono::Utc::now().timestamp())?
        .replace('-', ".");
    let pgn = example.pgn("Retained capture", &day);
    let archived = games::archive_game(
        chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner",
    )?;
    let game = &archived.game.id;
    let card = chess::id(&["game-puzzle-v1", game, "0"]);
    let mut predecessor = Database::predecessor(&database, db::OPENING_CORRECTION_SCHEMA)?;
    games::accept_game(&predecessor, &archived)?;
    let position = chess::position_id(&chess::position(example.fen)?);
    assert_eq!(games::record_capture(&predecessor, game, scanner::CAPTURE_V1, &scanner::CaptureFinding {
        ply: 0,
        position,
        fen: example.fen.into(),
        played: played.into(),
        captures: vec![example.missed.into()],
    })?, 1);
    let work = capture_publication::next(&predecessor, 0)?.context("Predecessor capture offer")?;
    let evidence = fixture_evidence(&work, example.missed)?;
    assert_eq!(
        capture_publication::submit(&mut predecessor, &work, &evidence, test_deadline())?,
        "published",
    );
    study_store::issue(&predecessor, Some((&card, "tactic")))?;
    let dataset = db::dataset(&predecessor)?;
    let attempt = study_store::state(&predecessor)?.context("Predecessor capture attempt")?;
    let missed = AnswerIntentV1 {
        dataset: dataset.clone(),
        attempt,
        action: AnswerAction::Play(played.into()),
    };
    let receipt = serde_json::to_value(review::answer(&mut predecessor, missed)?)?;
    assert_eq!(receipt["rating"], "Again");
    let old_feedback = serde_json::to_value(game_tactic_feedback::read(
        &predecessor, &card, example.fen, example.missed, "", Some(played),
    )?)?;
    assert_eq!(old_feedback["depth"], 10);
    drop(predecessor);
    Database::migrate_games(&database)?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let (stop, stopping) = oneshot::channel();
    let server = tokio::spawn(crate::serve_on(
        database.clone(),
        listener,
        None,
        false,
        async { let _ = stopping.await; },
        crate::start_study_preparation,
    ));
    let run = async {
        let http = reqwest::Client::builder().timeout(Duration::from_secs(3)).build()?;
        let db = Database::read(&database)?;
        let receipt: Value = serde_json::from_slice(&post(|| {
            http.post(format!("{origin}/api/games/jobs"))
                .json(&json!({"provider": "archive", "operation": "scan"}))
        }).await?)?;
        wait_for_job(&db, receipt["id"].as_i64().context("Archive scan id")?).await?;

        let socket = wire::socket_path(&database);
        let mut submitted = 0;
        loop {
            let next = deliver(&socket, &Request::NextShared).await?;
            let Some(work) = serde_json::from_value::<Option<Work>>(next["work"].clone())? else {
                break;
            };
            ensure!(work.game == *game && matches!(work.kind, FindingKind::Simple { .. }));
            submitted += 1;
            ensure!(submitted <= chess::legal(&chess::position(example.fen)?).len() + 2);
            qualify(&socket, work, &next, &example).await?;
        }
        let (outcome, feedback_records, active_captures): (String, u64, u64) = db.query_row(
            "SELECT outcome,
                    (SELECT count(*) FROM game_tactic_feedback WHERE card=?2),
                    (SELECT count(*) FROM tactics WHERE id=?2 AND retired=0 AND game_discovery=0)
             FROM simple_game_tactic_work WHERE game_id=?1 AND ply=0",
            rusqlite::params![game, card],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!((outcome.as_str(), feedback_records, active_captures), ("published", 1, 1));
        let feedback: Value = http.get(format!("{origin}/api/study/tactic-feedback/{attempt}?dataset={dataset}"))
            .send().await?.error_for_status()?.json().await?;
        assert_eq!(feedback, old_feedback);
        Ok::<_, anyhow::Error>(())
    }.await;
    let _ = stop.send(());
    let stopped = timeout(Duration::from_secs(10), server).await;
    run?;
    stopped??
}
