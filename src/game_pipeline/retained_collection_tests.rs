use super::*;
use crate::{
    chess,
    db::Database,
    game_payload_store::{self, Kind},
    tactic_worker_protocol::{Root, Score},
};
use std::time::Duration;

#[test]
fn retained_collection_batch_distinguishes_compact_reusable_and_new_occurrences() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for state in ["compact", "reusable", "new"] {
        let mut db = Database::init(&dir.path().join(state))?;
        let pgn = "[White \"Learner\"]\n[Black \"Other\"]\n[Date \"2026.12.01\"]\n\
                   [SetUp \"1\"]\n[FEN \"4k3/8/8/n7/8/8/8/R3K3 w - - 0 1\"]\n\n1. Ke2 1/2-1/2";
        let parsed = chess::parse_pgn(pgn, false, 1)?.remove(0)?;
        let archived = games::archive_game(parsed, "Learner")?;
        let Acceptance::Added(game) = games::accept_game(&db, &archived)? else {
            panic!("expected a new game");
        };
        let bytes = prepare_collection_tactics(
            &db,
            &game,
            Detector::Simple,
            1,
            Instant::now() + Duration::from_secs(5),
        )?;
        let observation: Observation = serde_json::from_slice(&bytes)?;
        let Observation::Simple(finding) = &observation else {
            panic!("expected a material finding");
        };
        let roots = finding.legal.len();
        assert!(roots > 0);
        let scores = serde_json::to_string(
            &finding
                .legal
                .iter()
                .map(|movement| Root {
                    first_move: movement.clone(),
                    score: Score::Centipawns { white: 0 },
                })
                .collect::<Vec<_>>(),
        )?;
        if state != "new" {
            let tx = db.transaction()?;
            capture_publication::simplest::record(&tx, 1, &game, finding, false)?;
            if state == "compact" {
                tx.execute(
                    "UPDATE simple_game_tactic_work SET outcome='kept',candidates='{}',
                    legal='[]',review_saved=1,cursor=?1",
                    [roots + 1],
                )?;
            } else {
                tx.execute(
                    "UPDATE simple_game_tactic_work SET engine='fixture',scores=?1,
                    cursor=?2,review_saved=1,outcome='kept'",
                    (&scores, roots + 1),
                )?;
                tx.execute(
                    "INSERT INTO game_puzzle_reuse_pending(work,archive)
                    SELECT id,1 FROM simple_game_tactic_work",
                    [],
                )?;
            }
            tx.commit()?;
        }
        db.execute(
            "INSERT INTO jobs(provider,username,operation,status,tactic_detector,detector_version)
            VALUES ('archive','','collection_material_all','running','simple_tactics',1)",
            [],
        )?;
        let job = db.last_insert_rowid();
        assert!(job_store::check_material_upgrade(&db).is_err());
        let file = "retained-material";
        game_payload_store::stage_fixture(&mut db, file, Kind::Detector, &bytes)?;
        seal_detector(&mut db, job, &game, file)?;
        db.execute("UPDATE jobs SET status='running' WHERE id=?1", [job])?;
        let batch = DetectorBatch {
            job,
            detector: Detector::Simple,
            version: 1,
            game,
            file: Some(file.into()),
            before: 0,
            after: bytes.len() as u64,
            findings: vec![observation],
            prefixes: Default::default(),
            finished: true,
            cursor: Some("settled".into()),
        };
        let tx = db.transaction()?;
        let admission = apply_detector_in(&tx, &batch, &MaterialAudits::new())?;
        tx.commit()?;
        assert_eq!(
            admission.searches,
            if state == "new" { roots as u64 } else { 0 }
        );
        let changed = i64::from(state != "compact");
        assert_eq!(
            db.query_row(
                "SELECT found FROM jobs WHERE id=?1 AND cursor='settled'",
                [job],
                |r| r.get::<_, i64>(0)
            )?,
            changed
        );
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM simple_game_tactic_work
            WHERE collection_detector_revision=1",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            changed
        );
        if state == "reusable" {
            assert_eq!(
                db.query_row(
                    "SELECT scores FROM simple_game_tactic_work
                WHERE collection_detector_revision=1 AND engine='fixture'",
                    [],
                    |r| r.get::<_, String>(0)
                )?,
                scores
            );
        }
    }
    Ok(())
}
