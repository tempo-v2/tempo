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
