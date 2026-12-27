//! An issued single-answer decision is still active when 116 adds comparisons.
//! The saved IndexedDB item, request body and key came from Chrome running
//! 7cff8321 ui/src/answer-journal.js (saveAnswer then nextSavedAnswer).
use crate::{
    chess,
    db::Database,
    review,
    study::{AnswerReceipt, AnswerWire},
    study_store,
};
use anyhow::{Result, ensure};
use serde_json::Value;

const PENDING: &str = r#"{"item":{"version":1,"dataset":"0044226688aaeecc0044226688aaeecc","attempt":1,"action":{"kind":"play","move":"e2e4"}},"body":{"dataset":"0044226688aaeecc0044226688aaeecc","attempt":1,"played":"e2e4"},"key":["0044226688aaeecc0044226688aaeecc",1,"e2e4"]}"#;

#[test]
fn schema_114_pending_answers_survive_contrast_upgrade() -> Result<()> {
    pending_answers_survive(114)
}

#[test]
fn schema_115_pending_answers_survive_contrast_upgrade() -> Result<()> {
    pending_answers_survive(115)
}

#[test]
fn schema_116_pending_answers_survive_capture_grants() -> Result<()> {
    pending_answers_survive(116)
}

fn pending_answers_survive(version: i32) -> Result<()> {
    // Run the current client's actual journal decoder on the predecessor entry.
    let decoded = std::process::Command::new("node")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "--input-type=module",
            "-e",
            r#"
            import {answerKey,answerPayload} from './ui/src/answer-journal.js';
            const {item}=JSON.parse(process.argv[1]);
            console.log(JSON.stringify({item,body:answerPayload(item),key:answerKey(item)}));
        "#,
            PENDING,
        ])
        .output()?;
    ensure!(
        decoded.status.success(),
        "{}",
        String::from_utf8_lossy(&decoded.stderr)
    );
    let recovered: Value = serde_json::from_slice(&decoded.stdout)?;
    assert_eq!(recovered, serde_json::from_str::<Value>(PENDING)?);
    let intent = || serde_json::from_value::<AnswerWire>(recovered["body"].clone()).map(Into::into);
    for accepted_lost in [true, false] {
        let files = tempfile::tempdir()?;
        let path = files.path().join("pending.sqlite");
        let mut prior = Database::create(&path, version)?;
        assert_eq!(Database::version(&prior)?, version);
        prior.execute(
            "UPDATE metadata SET dataset=?1",
            [recovered["item"]["dataset"].as_str().unwrap()],
        )?;
        prior.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES('retained','tactic','Tactic','white',?1,'retained',json_array('e2e4'))",
            [chess::fen(&chess::position("")?)],
        )?;
        study_store::issue(&prior, Some(("retained", "tactic")))?;
        assert_eq!(study_store::state(&prior)?, Some(1));
        let result = |db: &rusqlite::Connection| {
            db.query_row("SELECT result FROM attempts WHERE id=1", [], |r| {
                r.get::<_, Option<String>>(0)
            })
        };
        let original = if accepted_lost {
            Some(serde_json::to_vec(&review::answer(&mut prior, intent()?)?)?)
        } else {
            None
        };
        let before = result(&prior)?;
        assert_eq!(before.is_some(), accepted_lost);
        drop(prior);
        Database::migrate_games(&path)?;
        let mut upgraded = Database::init(&path)?;
        assert_eq!(Database::version(&upgraded)?, 117);
        assert_eq!(result(&upgraded)?, before);
        let active = serde_json::to_value(study_store::current(&upgraded)?.unwrap())?;
        assert_eq!(active["activity_mode"], "single_answer");
        assert_eq!(active["attempt"], 1);
        assert_eq!(active["dataset"], recovered["item"]["dataset"]);
        assert_eq!(!active["result"].is_null(), accepted_lost);
        let writes = upgraded.total_changes();
        let delivery = serde_json::to_vec(&review::answer(&mut upgraded, intent()?)?)?;
        if let Some(prior_delivery) = original {
            assert_eq!(prior_delivery, delivery);
            assert_eq!(upgraded.total_changes(), writes);
        } else {
            assert!(upgraded.total_changes() > writes);
        }
        let saved = result(&upgraded)?.unwrap();
        let receipt: AnswerReceipt = serde_json::from_str(&saved)?;
        assert!(matches!(receipt, AnswerReceipt::Versioned { .. }));
        let settled = upgraded.total_changes();
        assert_eq!(
            serde_json::to_vec(&review::answer(&mut upgraded, intent()?)?)?,
            delivery
        );
        assert_eq!(upgraded.total_changes(), settled);
        assert_eq!(result(&upgraded)?.unwrap(), saved);
        assert!(crate::contrast::current(&upgraded)?.is_none());
    }
    Ok(())
}

#[test]
fn retained_full_line_never_inherits_capture_credit() -> Result<()> {
    use crate::{capture_recall, daily_store, full_line::Move, queue_store, study::{Activity, Next},
        tactic_capture::Command, tactic_import};
    let files = tempfile::tempdir()?;
    let path = files.path().join("retained-capture.sqlite");
    let mut db = Database::create(&path, 116)?;
    let dataset = crate::db::dataset(&db)?;
    let command = Command::<tactic_import::Input> {
        dataset: dataset.clone(),
        request: "00000000-0000-4000-8000-000000000012".into(),
        input: serde_json::from_str(r#"{"pgn":"1. e4 e5 2. Nf3 *"}"#)?,
    };
    let key = command.key("capture-pgn-v1")?;
    let prepared = tactic_import::fixture(command.input)?;
    let card = tactic_import::apply_authored(&mut db, &prepared)?.id;
    let now = chrono::Utc::now().timestamp();
    db.execute("INSERT INTO learning VALUES(?1,5,3,?2,?3)", (&card, now - 172800, now - 86400))?;
    while !queue_store::seed_batch(&mut db)? {}
    daily_store::prepare_test_day(&mut db, now)?;
    key.apply(&mut db, &prepared)?;
    let next = |after| (Next { after, dataset: Some(dataset.clone()) }, Some(queue_store::TacticSource::Captured));
    let prior = review::next_requested(&mut db, next(None))?.unwrap();
    let Activity::FullLine { puzzle, .. } = prior.activity else { panic!("expected captured review") };
    let movement = |step, played: &str| Move {
        dataset: dataset.clone(), play: puzzle.play, step, played: Some(played.into()),
    };
    review::move_full_line(&mut db, movement(0, "e2e4"), review::FullLineSurface::Study)?;
    let memory = crate::db::learning_snapshot(&db, &card)?;
    drop(db);
    Database::migrate_games(&path)?;
    let mut db = Database::init(&path)?;
    assert_eq!(study_store::state(&db)?, Some(prior.attempt));
    assert!(!capture_recall::granted(&db, &card, prior.attempt)?);
    review::move_full_line(&mut db, movement(2, "g1f3"), review::FullLineSurface::Study)?;
    assert_eq!(crate::db::learning_snapshot(&db, &card)?, memory);
    assert!(capture_recall::needs_confirmation(&db, &card)?);
    let fresh = review::next_requested(&mut db, next(Some(prior.attempt)))?.unwrap();
    assert!(capture_recall::granted(&db, &card, fresh.attempt)?);
    Ok(())
}
