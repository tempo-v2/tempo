use super::*;
use crate::{catalog, db::Database, opening_disclosure_tests::issue_blind_position};

#[test]
fn transfer_is_atomic_addressed_replayable_and_respects_disclosure() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("notes.sqlite3");
    let mut db = Database::init(&path)?;
    let line = catalog::OpeningInput {
        name: "Sicilian".into(),
        color: "white".into(),
        start_at: 0,
        route: chess::Route {
            fen: "".into(),
            moves: ["e2e4", "c7c5", "g1f3"].map(str::to_owned).to_vec(),
        },
    };
    let repertoire = catalog::save_opening(&db, &line, None)?;
    let dataset = db::dataset(&db)?;
    let scope = || Scope {
        dataset: dataset.clone(),
        repertoire: repertoire.clone(),
        color: "white".into(),
    };
    let change = |ply, movement: &str, expected| -> Result<Change> {
        Ok(Change {
            fen: chess::fen(&chess::board_at(&line.route, ply)?),
            movement: movement.into(),
            expected,
            note: MistakeNote {
                text: "Watch the fork".into(),
                shapes: vec![("d4".into(), None)],
            },
        })
    };
    let command = |id: u8, notes| Import {
        scope: scope(),
        request: format!("{id:032x}"),
        notes,
    };
    let first = || -> Result<Import> {
        Ok(command(
            1,
            vec![change(0, "a2a3", 0)?, change(2, "d2d4", 0)?],
        ))
    };
    let result = import(&mut db, first()?)?;
    assert_eq!(result["saved"], 2);
    let mut other = Database::init(&dir.path().join("other.sqlite3"))?;
    assert_ne!(db::dataset(&other)?, dataset);
    let other_writes = other.total_changes();
    let missing = || -> Result<Import> { Ok(command(9, vec![change(2, "b2b3", 0)?])) };
    for pending in [first()?, missing()?] {
        let error = import(&mut other, pending).unwrap_err();
        assert!(error.is::<db::DatasetMismatch>());
        assert!(!error.is::<Rejected>());
    }
    assert_eq!(other.total_changes(), other_writes);
    let writes = db.total_changes();
    assert_eq!(import(&mut db, first()?)?, result);
    assert_eq!(db.total_changes(), writes);
    let saved = import(&mut db, missing()?)?;
    assert_eq!(saved["saved"], 1);
    let writes = db.total_changes();
    assert_eq!(import(&mut db, missing()?)?, saved);
    assert_eq!(db.total_changes(), writes);
    let snapshot = export(&mut db, scope())?;
    assert_eq!(snapshot["lines"][0]["moves"], json!(line.route.moves));
    assert_eq!(snapshot["notes"].as_array().unwrap().len(), 3);

    for invalid in [
        change(2, "g1f3", 0)?,
        change(2, "d2d4", 0)?,
        change(0, "h2h3", 0)?,
        change(1, "e7e5", 0)?,
    ] {
        let error = import(&mut db, command(2, vec![change(0, "h2h3", 0)?, invalid])).unwrap_err();
        assert!(error.is::<Rejected>());
        assert_eq!(export(&mut db, scope())?, snapshot);
    }
    let mut replacement = change(0, "a2a3", 1)?;
    replacement.note.text = "Newer text".into();
    import(&mut db, command(2, vec![replacement]))?;
    issue_blind_position(&mut db, &["e2e4", "c7c5"], "g1f3")?;
    assert!(
        export(&mut db, scope())
            .unwrap_err()
            .is::<study_disclosure::OpeningAnswerWithheld>()
    );
    let preview_at = |ply, movement: Option<&str>| -> Result<Preview> {
        Ok(Preview {
            scope: scope(),
            notes: vec![Address {
                fen: chess::fen(&chess::board_at(&line.route, ply)?),
                movement: movement.map(str::to_owned),
            }],
        })
    };
    let interrupted = preview(&mut db, preview_at(0, None)?, &|| true).unwrap_err();
    assert!(interrupted.is::<crate::optional_read::Unavailable>());
    let preview = |db: &mut Connection, input| super::preview(db, input, &|| false);
    let expected = preview(&mut db, preview_at(0, Some("a2a3"))?)?;
    assert_eq!(expected["notes"][0]["note"]["text"], "Newer text");
    assert_eq!(expected["notes"][0]["revision"], 2);
    assert_eq!(preview(&mut db, preview_at(0, None)?)?, expected);
    assert!(preview(&mut db, preview_at(2, Some("d2d4"))?).is_err());
    assert!(preview(&mut db, preview_at(0, Some("e2e4"))?).is_err());
    assert_eq!(
        preview(&mut db, preview_at(0, Some("h2h3"))?)?["notes"][0]["revision"],
        0
    );
    assert!(import(&mut db, command(3, vec![change(2, "d2d4", 1)?])).is_err());
    assert_eq!(import(&mut db, first()?)?, result);
    assert!(import(&mut db, command(1, vec![change(0, "a2a3", 2)?])).is_err());
    let revision: i64 = db.query_row(
        "SELECT revision FROM mistake_notes WHERE movement='a2a3'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(revision, 2);

    // The real preview must neither load the route nor decode an unrelated note.
    db.execute(
        "UPDATE mistake_notes SET note='broken' WHERE movement='d2d4'",
        [],
    )?;
    db.flush_prepared_statement_cache();
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
        AuthAction::Read {
            table_name: "openings" | "active_opening_routes",
            ..
        } => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    assert_eq!(preview(&mut db, preview_at(0, Some("a2a3"))?)?, expected);
    assert_eq!(preview(&mut db, preview_at(0, None)?)?, expected);
    Ok(())
}
