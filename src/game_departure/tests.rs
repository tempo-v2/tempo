use super::*;
use crate::{db::Database, games, providers};
use serde_json::json;

#[test]
fn migration_uses_each_verified_games_basis_and_the_latest_compatible_date() -> Result<()> {
    for version in [39, 40] {
        check_predecessor(version)?;
    }
    Ok(())
}

fn check_predecessor(version: i32) -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("predecessor.sqlite3");
    let db = Database::predecessor(&path, version)?;
    db.execute("INSERT INTO book_miss_preparations VALUES ('old-run')", [])?;
    let book = opening_book::revision(&db)?;
    let target = json!({"card_id":"card","repertoire_id":"rep","position_id":"position",
        "color":"white","expected_uci":"e2e4","answer_version":"v"});
    for ordinal in 1..=32 {
        let pgn = format!(
            "[White \"Learner\"]\n[Black \"Player{ordinal}\"]\n[Result \"1-0\"]\n\n1. d4 d5 2. Nf3 Nc6 1-0\n"
        );
        let game = providers::upload_record(std::io::Cursor::new(pgn), 0, "Learner")?
            .unwrap()
            .0
            .unwrap();
        let games::Acceptance::Added(id) = games::accept_game(&db, &game)? else {
            panic!("expected a distinct game")
        };
        let (day, basis, movement) = match ordinal {
            31 => ("2026-11-24", json!(book), "d2d4"),
            32 => ("2026-11-30", json!("malformed"), "g1f3"),
            _ => ("2026-11-21", json!(book), "c2c4"),
        };
        let source_day = match ordinal {
            29 => None,
            30 => Some("unverified"),
            31 => Some("2026-11-25"),
            _ => Some(day),
        };
        db.execute(
            "INSERT INTO book_miss_item(run,cohort,ordinal,game_id,day,result,preview,detail)
            VALUES ('old-run','future',?1,?2,?3,'again',?4,?5)",
            params![
                ordinal,
                id,
                day,
                json!({"command":{"expected":{"authoring_revision":basis}}}).to_string(),
                json!({"origin":{"source_date":source_day},"target":target,"ply":0,"played_uci":movement}).to_string()
            ],
        )?;
    }
    drop(db);
    Database::migrate_games(&path)?;
    Database::migrate_games(&path)?;
    let mut db = Database::open(&path)?;
    // The old recovery window day is independent of the source chronology.
    db.execute(
        "UPDATE book_miss_item SET day='2026-11-26' WHERE ordinal=1",
        [],
    )?;
    // Canonical route migration advances authoring. The older verified
    // facts survive, but cannot be shown for the replacement basis.
    assert!(opening_book::revision(&db)? > book);
    assert!(latest(&db, "card", "position", "v")?.is_none());

    // Observe the migrated facts under the exact predecessor basis.
    let predecessor_basis = db.transaction()?;
    predecessor_basis.execute("UPDATE daily_clock SET authoring=?1", [book])?;
    let cue = latest(&predecessor_basis, "card", "position", "v")?.unwrap();
    assert_eq!(
        (cue.day.as_str(), cue.movement.as_str()),
        ("2026-11-25", "d2d4")
    );
    assert_eq!(
        predecessor_basis.query_row("SELECT count(*) FROM verified_game_departure", [], |r| r
            .get::<_, i64>(0))?,
        29
    );
    assert!(latest(&predecessor_basis, "card", "position", "older-answer")?.is_none());
    predecessor_basis.rollback()?;
    assert!(latest(&db, "card", "position", "v")?.is_none());
    Ok(())
}

#[test]
fn queue_reseed_preserves_the_published_book_basis_and_verified_cue() -> Result<()> {
    for predecessor in [77, 94, crate::db::GAME_PAYLOAD_INCOMPLETE] {
        check_queue_reseed(predecessor)?;
    }
    Ok(())
}

fn check_queue_reseed(predecessor: i32) -> Result<()> {
    use crate::{book_miss, catalog, chess, db, opening_catalog, queue_store};

    let root = tempfile::tempdir()?;
    let path = root.path().join("published-book.sqlite3");
    let fixture_schema = if predecessor == db::GAME_PAYLOAD_INCOMPLETE { 94 } else { predecessor };
    let db = Database::predecessor(&path, fixture_schema)?;
    catalog::save_opening(
        &db,
        &catalog::OpeningInput {
            name: "Published opening".into(),
            color: "white".into(),
            start_at: 0,
            route: chess::Route {
                fen: chess::fen(&chess::position("")?),
                moves: vec!["e2e4".into()],
            },
        },
        None,
    )?;
    let epoch = opening_book::revision(&db)?;
    let (card, position, version): (String, String, String) = db.query_row(
        "SELECT id,position_id,answer_version FROM active_cards WHERE kind='opening'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if predecessor != 77 {
        db.execute_batch(
            "DROP TRIGGER book_reply_insert;
             DROP TRIGGER book_reply_delete;
             DROP TRIGGER book_reply_quarantine;
             DROP TRIGGER book_reply_definition;
             DROP TRIGGER daily_available_insert;
             CREATE TRIGGER daily_available_insert AFTER INSERT ON prepared_queue BEGIN
                 UPDATE daily_clock SET authoring=authoring+(new.active=1 AND new.kind='opening');
             END;
             CREATE TRIGGER game_output_reclaimed AFTER DELETE ON game_payload
             WHEN OLD.output_job IS NOT NULL BEGIN
                 DELETE FROM game_output_lease WHERE job=OLD.output_job AND EXISTS(
                     SELECT 1 FROM jobs WHERE id=OLD.output_job AND status='done'
                 );
             END;",
        )?;
        if predecessor == db::GAME_PAYLOAD_INCOMPLETE {
            db.execute("UPDATE game_payload_migration SET ready=0 WHERE singleton=1", [])?;
            db.pragma_update(None, "user_version", predecessor)?;
        }
    }
    drop(db);
    if predecessor != 77 {
        let error = Database::init(&path).err().expect("earlier candidate must not serve");
        assert!(error.to_string().contains("migrate-games"), "{error:#}");
    }
    Database::migrate_games(&path)?;
    Database::migrate_games(&path)?;
    let mut db = Database::init(&path)?;
    assert_eq!(opening_book::revision(&db)?, epoch);
    assert_eq!(Database::version(&db)?, db::SCHEMA);
    assert!(!db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='game_output_reclaimed')",
        [],
        |row| row.get::<_, bool>(0),
    )?);

    let dataset = db::dataset(&db)?;
    let run = "6f9509c0-ec7a-406a-b089-c0637b93b725".to_owned();
    let proposal = book_miss::prepare(
        &mut db,
        book_miss::RunCommand { dataset: dataset.clone(), run: run.clone() },
    )?;
    assert_eq!(proposal["state"], "preparing");
    let pgn = b"[White \"Learner\"]\n[Black \"Peer\"]\n[Result \"1-0\"]\n\n1. d4 d5 1-0\n";
    let game = providers::upload_record(std::io::Cursor::new(pgn), 0, "Learner")?
        .unwrap().0.unwrap();
    let games::Acceptance::Added(game) = games::accept_game(&db, &game)? else {
        panic!("expected a distinct archived game")
    };
    db.execute(
        "INSERT INTO book_miss_item
         (run,cohort,ordinal,game_id,day,result,detail,verified_book,verified_card,
          verified_position,verified_version,verified_ply,verified_move,verified_source_day)
         VALUES (?1,'backfill',1,?2,'2026-11-25','again','{}',?3,?4,?5,?6,0,'d2d4','2026-11-25')",
        params![run, game, epoch, card, position, version],
    )?;

    // Drop the disposable addressed row, then exercise the real Queue bootstrap.
    queue_store::reclaim_opening_projection(&db, &card)?;
    db.execute("UPDATE prepared_queue_state SET ready=0,cursor=''", [])?;
    assert!(queue_store::seed_batch(&mut db)?);
    assert!(queue_store::can_repeat(&db, &card)?);
    db.execute("UPDATE prepared_queue SET active=0 WHERE card_id=?1", [&card])?;
    db.execute("UPDATE prepared_queue SET active=1 WHERE card_id=?1", [&card])?;
    db.execute(
        "INSERT INTO opening_catalog_reply
         SELECT m.repertoire,m.color,m.generation+100,m.card,m.position,m.quarantined,m.epoch,m.context,m.title
         FROM opening_catalog_head h CROSS JOIN opening_catalog_reply m
         ON (h.repertoire,h.color,h.generation)=(m.repertoire,m.color,m.generation)
         WHERE m.card=?1",
        [&card],
    )?;
    db.execute("UPDATE cards SET title='New display name' WHERE id=?1", [&card])?;

    assert_eq!(opening_book::revision(&db)?, epoch);
    assert_eq!(latest(&db, &card, &position, &version)?.unwrap().movement, "d2d4");
    let status = || book_miss::status(&db.unchecked_transaction()?, book_miss::StatusQuery { dataset: dataset.clone(), after: 0 }, &[], &|| Ok(()));
    assert_eq!(status()?["state"], "preparing");

    opening_catalog::retire_reply(&db, &card)?;
    assert!(opening_book::revision(&db)? > epoch);
    assert!(latest(&db, &card, &position, &version)?.is_none());
    assert_eq!(status()?["state"], "stale");
    Ok(())
}

#[test]
fn stopped_migration_rejects_unsupported_earlier_candidate_layout() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("candidate.sqlite3");
    let db = Database::init(&path)?;
    db.execute_batch("DROP INDEX daily_new_priority_ordinal; DROP TRIGGER book_reply_insert;")?;
    drop(db);
    let error = Database::migrate_games(&path).expect_err("earlier candidate layout must fail");
    assert!(error.to_string().contains("earlier candidate layout is unsupported"), "{error:#}");
    let error = Database::init(&path).err().expect("earlier candidate must still be unservable");
    assert!(error.to_string().contains("migrate-games"), "{error:#}");
    Ok(())
}
