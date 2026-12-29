use super::*;
use crate::db::Database;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use serde_json::{Value, json};

#[test]
fn position_projection_unites_transpositions_without_payloads() -> Result<()> {
    let fixture = tempfile::tempdir()?;
    let path = fixture.path().join("positions.sqlite3");
    let writer = Database::init(&path)?;
    let save = |moves: &[&str], book: Option<&str>| {
        catalog::save_opening(
            &writer,
            &catalog::OpeningInput {
                name: "Gap continuation".into(),
                color: "white".into(),
                route: chess::Route {
                    fen: "".into(),
                    moves: moves.iter().map(ToString::to_string).collect(),
                },
                start_at: 0,
            },
            book,
        )
    };
    let path_a = ["d2d4","g8f6","c2c4","g7g6","b1c3"];
    let path_b = ["d2d4","g7g6","c2c4","g8f6","b1c3"];
    let book = save(&[&path_a[..], &["f8g7"]].concat(), None)?;
    let dataset = db::dataset(&writer)?;
    let lookup = |moves: &[&str], withheld: &[String], position: bool| -> Result<Value> {
        let reader = Database::read(&path)?;
        reader.authorizer(Some(|event: AuthContext<'_>| match event.action {
            AuthAction::Read { table_name, .. } if matches!(table_name,
                "repertoire_choices" | "opening_catalog_head" | "opening_catalog_line"
                | "opening_line_edge" | "opening_line_revision") => Authorization::Allow,
            AuthAction::Select | AuthAction::Function { .. } => Authorization::Allow,
            _ => Authorization::Deny,
        }));
        reader.progress_handler(20_000, Some(|| true));
        let mut input: Input = serde_json::from_value(json!({
            "dataset": dataset,"book": {"id":book,"color":"white"},"moves":moves,
        }))?;
        if position { input.projection = Some(Projection::Position); }
        else {
            // Controlled negative probe of the removed line hydration.
            reader.prepare("SELECT name,start_at FROM published_opening_payloads WHERE id=?1")?;
        }
        Ok(serde_json::to_value(read(&reader, input, withheld, &|| false)?)?)
    };
    // Negative control: the former complete-lines consumer needs forbidden payloads.
    assert!(lookup(&path_a, &[], false).is_err());
    assert_eq!(lookup(&path_a, &[], true)?["books"][0]["next"], json!(["f8g7"]));
    // Unpublished support must not consume the visible query's SQL budget.
    writer.execute("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<125000)
          INSERT INTO opening_line_edge SELECT repertoire,color,position,movement,'!'||printf('%07d',i)||'a',ply,generation+1
          FROM opening_line_edge,n WHERE line=?1 AND ply=5", [&book])?;
    // Grow the other side too, with active unrelated canonical routes.
    writer.execute("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<20000)
          INSERT INTO openings(id,repertoire_id,name,color,route,start_at,archived)
          SELECT '!'||printf('%07d',i)||'b',?1,'Other','white','{}',0,1 FROM n", [&book])?;
    writer.execute("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<20000)
          INSERT INTO opening_catalog_line SELECT repertoire,color,generation,'!'||printf('%07d',i)||'b',drill_root,json_array('e2e4')
          FROM opening_catalog_line,n WHERE line=?1", [&book])?;
    assert_eq!(lookup(&path_a, &[], true)?["books"][0]["next"], json!(["f8g7"]));
    // Lose a full set of staging turns in the current generation. A
    // repeated position may occupy many plies but only one ID per draft.
    let (at, movement):(String,String)=writer.query_row(
        "SELECT position,movement FROM opening_line_edge WHERE line=?1 AND ply=5",
        [&book], |row|Ok((row.get(0)?,row.get(1)?)))?;
    for i in 0..64 {
        let line=format!("!{i:07}c");
        assert!(crate::opening_edges::reserve(&writer, &book, "white", &line)?);
        for start in [0, 120, 240] {
            crate::opening_edges::write(&writer,&book,"white",&line,
                &vec![(at.clone(),movement.clone());120],start)?;
        }
    }
    assert!(!crate::opening_edges::reserve(&writer, &book, "white", "overflow")?);
    assert_eq!(lookup(&path_a,&[],true)?["books"][0]["next"], json!(["f8g7"]));
    writer.execute("UPDATE opening_edge_pending SET expires=0",[])?;
    for _ in 0..192 {
        if !crate::opening_edges::expired(&writer)? {break;}
        let before=writer.total_changes();
        crate::opening_edges::reclaim(&writer)?;
        assert!(writer.total_changes()-before<=127);
    }
    assert!(!crate::opening_edges::expired(&writer)?);
    assert_eq!(lookup(&path_a,&[],true)?["books"][0]["next"], json!(["f8g7"]));
    let sibling = save(&[&path_b[..], &["d7d5"]].concat(), Some(&book))?;
    let result = lookup(&path_a, &[], true)?;
    let facts = &result["books"][0];
    let mut next: Vec<String> = serde_json::from_value(facts["next"].clone())?;
    next.sort();
    assert_eq!(next, ["d7d5", "f8g7"]);
    assert!(facts.get("lines").is_none());
    let via = [&path_a[..], &["d7d5"]].concat();
    let result = lookup(&via, &[], true)?;
    assert_eq!(result["books"][0]["matched"], 5);
    assert_eq!(result["books"][0]["covered"], 6);
    assert_eq!(result["books"][0]["saved_last"], true);
    let result = lookup(&via, &[chess::position_id(&chess::position("")?)], true)?;
    assert_eq!(result["replies_withheld"], true);
    assert_eq!(result["books"][0]["next"], json!([]));
    assert_eq!(result["books"][0]["saved_last"], false);
    writer.execute("UPDATE openings SET archived=1 WHERE id=?1", [&sibling])?;
    assert_eq!(lookup(&path_a, &[], true)?["books"][0]["next"], json!(["f8g7"]));
    Ok(())
}

#[test]
fn published_path_and_conflict_use_only_addressed_openings() -> Result<()> {
    let fixture = tempfile::tempdir()?;
    let path = fixture.path().join("browse.sqlite3");
    let writer = Database::init(&path)?;
    let save = |name: &str, moves: &[&str], book: Option<&str>, start_at| {
        catalog::save_opening(
            &writer,
            &catalog::OpeningInput {
                name: name.into(),
                color: "white".into(),
                route: chess::Route {
                    fen: "".into(),
                    moves: moves.iter().map(ToString::to_string).collect(),
                },
                start_at,
            },
            book,
        )
    };
    let prefix = ["e2e4", "c7c6", "g1f3", "d7d5", "e4d5", "c6d5", "d2d4"];
    let saved = [&prefix[..], &["b8c6", "f1b5"]].concat();
    let played = [&prefix[..], &["g8f6", "b1c3", "b8c6", "f1b5"]].concat();
    let book = save("Caro-Kann", &saved, None, 0)?;
    let line = &book;
    let dataset = db::dataset(&writer)?;
    let make_input = |moves: &[&str]| -> Result<Input> {
        Ok(serde_json::from_value(json!({
            "dataset": dataset, "book": {"id":book, "color":"white"}, "moves": moves,
        }))?)
    };
    // The mounted Spar picker asks for this projection. Example labels and
    // payloads can be unavailable while membership and next moves still work.
    let restricted = Database::read(&path)?;
    restricted.authorizer(Some(|event: AuthContext<'_>| match event.action {
        AuthAction::Read { table_name: "repertoire_choices", column_name, .. }
            if matches!(column_name, "repertoire_id" | "color") => Authorization::Allow,
        AuthAction::Read { table_name, .. } if matches!(table_name,
            "opening_catalog_head" | "opening_catalog_line" | "opening_line_revision") => Authorization::Allow,
        AuthAction::Select | AuthAction::Function { .. } => Authorization::Allow,
        _ => Authorization::Deny,
    }));
    let mut addressed = make_input(&prefix)?;
    addressed.projection = Some(Projection::Prefix);
    let picked = serde_json::to_value(read(&restricted, addressed, &[], &|| false)?)?;
    assert_eq!(picked["kind"], "prefix");
    assert_eq!(picked["matched"], prefix.len());
    assert_eq!(picked["next"], json!(["b8c6"]));
    assert!(picked["spar_basis"].is_string());
    // The selected book projection needs metadata and indexed position edges.
    assert!(read(&restricted, make_input(&prefix)?, &[], &|| false).is_err());
    let lookup = |moves: &[&str]| -> Result<Value> {
        let reader = Database::read(&path)?;
        reader.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read { table_name, .. }
                if [
                    "metadata",
                    "repertoire_choices",
                    "opening_catalog_head",
                    "opening_catalog_line",
                    "opening_line_revision",
                    "opening_line_edge",
                ]
                .contains(&table_name) =>
            {
                Authorization::Allow
            }
            AuthAction::Select
            | AuthAction::Function { .. }
            | AuthAction::Transaction { .. } => Authorization::Allow,
            _ => Authorization::Deny,
        }));
        let result = read(&reader, make_input(moves)?, &[], &|| false)?;
        assert_eq!(reader.total_changes(), 0);
        Ok(serde_json::to_value(result)?)
    };
    let departure = lookup(&played)?;
    assert_eq!(departure["books"][0]["matched"], 7);
    assert_eq!(departure["books"][0]["departure_next"], json!(["b8c6"]));
    assert!(departure["books"][0].get("lines").is_none());
    let end = lookup(&[&saved[..], &["g8f6"]].concat())?;
    assert_eq!(end["books"][0]["matched"], saved.len());
    assert_eq!(end["books"][0]["next"], json!([]));
    let other_order = [
        "g1f3", "c7c6", "e2e4", "d7d5", "e4d5", "c6d5", "d2d4", "b8c6",
    ];
    assert_eq!(lookup(&other_order)?["books"][0]["matched"], 0);
    let alternative = [&saved[..8], &["c2c4", "g8f6", "b1c3"]].concat();
    let conflict_lookup = || -> Result<Value> {
        let reader = Database::read(&path)?;
        reader.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name: "openings",
                column_name: "route",
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let result = conflict(
            &reader,
            serde_json::from_value(json!({
                "dataset": dataset, "book": {"id":book, "color":"white"},
                "moves": alternative, "start_at": 8,
            }))?,
            &[],
            &|| false,
        )?;
        assert_eq!(reader.total_changes(), 0);
        Ok(serde_json::to_value(result)?)
    };
    let conflict_result = conflict_lookup()?;
    assert_eq!(conflict_result["saved"], "f1b5");
    assert_eq!(conflict_result["proposed"], "c2c4");
    assert_eq!(conflict_result["witness"]["line_id"], *line);
    assert_eq!(conflict_result["witness"]["ply"], 8);
    save("Caro-Kann after Nf6", &played, Some(&book), 8)?;
    let now_covered = lookup(&played)?;
    assert_eq!(now_covered["books"][0]["matched"], played.len());
    assert_eq!(now_covered["books"][0]["saved_last"], true);
    crate::opening_catalog::set_test_canonical_route(&writer, line, None)?;
    let unavailable = lookup(&saved)?;
    assert_eq!(unavailable["books"][0]["saved_last"], false);
    for route in [None, Some(r#"{"fen":"invalid","moves":["e2e4"]}"#)] {
        writer.execute(
            "UPDATE openings SET canonical_route=?2 WHERE id=?1",
            (line, route),
        )?;
        let missing_witness = conflict_lookup()?;
        assert_eq!(missing_witness["saved"], "f1b5");
        assert_eq!(missing_witness["proposed"], "c2c4");
        assert!(missing_witness["witness"].is_null());
    }
    Ok(())
}
