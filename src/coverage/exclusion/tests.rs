use super::*;
use crate::Database;
use axum::{body::to_bytes, http::StatusCode, response::IntoResponse};
use rusqlite::hooks::{AuthAction, Authorization};

#[tokio::test]
async fn outside_moves_uses_its_own_reader_and_receipts_without_a_priority_report() -> Result<()>
{
    use std::{future::IntoFuture, sync::Arc, time::Duration};

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("outside.sqlite");
    let db = Database::init(&path)?;
    let dataset = db::dataset(&db)?;
    db.execute_batch(
        "INSERT INTO repertoire_choices(repertoire_id,color,example_line) VALUES
                ('italian','white','Italian'),('other','black','French');
             INSERT INTO opening_variant(id,base,color,name) VALUES('evans','italian','white','Evans');
             DROP TABLE priority_gap_head;",
    )?;
    db.execute(
        "INSERT INTO repertoire_choices(repertoire_id,color,example_line) VALUES(?1,'white','Too long')",
        ["a".repeat(MAX_TARGET_BYTES + 1)],
    )?;
    let writer = writer::Writer::start(Database::open(&path)?, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let app = Arc::new(crate::Runtime::new(path.clone(), writer, None));
    let server =
        tokio::spawn(axum::serve(listener, crate::router(dir.path(), port, app)).into_future());
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(4))
        .build()?;
    let endpoint = format!("http://127.0.0.1:{port}/api/coverage/exclusions");
    let route = chess::Route {
        fen: super::super::STARTING_FEN.into(),
        moves: vec![],
    };
    let edge = json!({"color":"white","movement":"e2e4","target":"evans","route":route});
    let address = edge.to_string();
    let request = |edge: &str| {
        client
            .get(&endpoint)
            .query(&[("dataset", dataset.as_str()), ("handoff", edge)])
    };
    let get = || request(&address);

    let report_reader = optional_read::Reader::CoverageGaps.slot().try_acquire()?;
    let run = async {
        let empty: Value = get().send().await?.error_for_status()?.json().await?;
        assert_eq!(empty["marks"], json!([]));
        assert_eq!(empty["handoff"]["san"], "e4");
        assert_eq!(empty["handoff"]["target_available"], true);
        assert_eq!(empty["handoff"]["targets"], json!([
            {"id":"italian","name":"Italian"},
            {"id":"evans","name":"Italian · Evans"}
        ]));
        let mark = json!({
            "dataset":dataset, "command":"00000000-0000-0000-0000-000000000001",
            "revision":0,"excluded":true,"color":"white","movement":"e2e4","target":"evans","route":route
        });
        let post = |body: &Value| client.post(&endpoint).json(body).send();
        let accepted: Value = post(&mark).await?.error_for_status()?.json().await?;
        assert_eq!(accepted["revision"], 1);
        db.execute("UPDATE repertoire_choices SET example_line='King Pawn' WHERE repertoire_id='italian'", [])?;
        let marked: Value = get().send().await?.error_for_status()?.json().await?;
        assert_eq!(marked["revision"], 1);
        assert_eq!(marked["marks"][0]["target_name"], "King Pawn · Evans");
        assert_eq!(marked["handoff"]["targets"][1]["name"], "King Pawn · Evans");

        db.execute(
            "WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<126)
                 INSERT INTO opening_variant(id,base,color,name)
                 SELECT printf('variant-%03d',i),'italian','white',printf('Variant %03d',i) FROM n",
            [],
        )?;
        let choices = |page: &Value| {
            page["handoff"]["targets"].as_array().unwrap().iter()
                .map(|target| target["id"].as_str().unwrap().to_owned()).collect::<Vec<_>>()
        };
        let full: Value = get().send().await?.error_for_status()?.json().await?;
        let selected = choices(&full);
        assert_eq!(selected.len(), MAX_CHOICES);
        assert_eq!(selected.last().map(String::as_str), Some("variant-125"));
        let mut beyond_cap = edge.clone();
        beyond_cap["target"] = json!("variant-126");
        let direct: Value = request(&beyond_cap.to_string())
            .send().await?.error_for_status()?.json().await?;
        assert_eq!(direct["handoff"]["target_available"], true);
        assert_eq!(choices(&direct), selected);
        db.execute("UPDATE opening_variant SET name='A first label' WHERE id='variant-126'", [])?;
        db.execute(
            "UPDATE repertoire_choices SET example_line=?1 WHERE repertoire_id='italian'",
            ["\u{1}".repeat(4096)],
        )?;
        let bounded: Value = get().send().await?.error_for_status()?.json().await?;
        assert_eq!(choices(&bounded), selected, "display names do not change the admitted addresses");
        assert_eq!(bounded["marks"][0]["target_name"], "italian · Evans");
        assert_eq!(bounded["handoff"]["targets"][0]["name"], "italian");
        db.execute("DELETE FROM opening_variant WHERE id LIKE 'variant-%'", [])?;
        db.execute("UPDATE repertoire_choices SET example_line='King Pawn' WHERE repertoire_id='italian'", [])?;

        let invalid: Value = request(&"a".repeat(MAX_HANDOFF_BYTES + 1))
            .send().await?.error_for_status()?.json().await?;
        assert_eq!(invalid["handoff"], json!({"status":"unavailable"}));
        assert_eq!(invalid["marks"], marked["marks"]);

        let blind = db.unchecked_transaction()?;
        let position = chess::position_id(&chess::position(&route.fen)?);
        blind.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                 VALUES('blind','tactic','Blind fixture','white',?1,?2,'[\"e2e4\"]')",
            (&route.fen, position),
        )?;
        crate::study_store::issue(&blind, Some(("blind", "tactic")))?;
        blind.commit()?;
        let hidden: Value = get().send().await?.error_for_status()?.json().await?;
        assert_eq!(hidden["marks"], json!([null]));
        assert_eq!(hidden["handoff"], json!({"status":"withheld"}));
        let mut prefix = edge.clone();
        prefix["route"]["moves"] = json!(["e2e4","e7e5"]);
        prefix["movement"] = json!("g1f3");
        let hidden_prefix: Value = request(&prefix.to_string())
            .send().await?.error_for_status()?.json().await?;
        assert_eq!(hidden_prefix["handoff"], json!({"status":"withheld"}));
        let replay_while_blind: Value = post(&mark).await?.error_for_status()?.json().await?;
        assert_eq!(replay_while_blind, accepted);
        crate::study_store::issue(&db, None)?;

        db.execute("DELETE FROM opening_variant WHERE id='evans'", [])?;
        let retained: Value = get().send().await?.error_for_status()?.json().await?;
        assert_eq!(retained["marks"][0]["target"], "evans");
        assert_eq!(retained["marks"][0]["target_name"], Value::Null);
        assert_eq!(retained["handoff"]["target_available"], false);
        assert_eq!(retained["handoff"]["targets"], json!([{"id":"italian","name":"King Pawn"}]));
        db.execute("DROP TABLE opening_variant", [])?;
        let unavailable: Value = get().send().await?.error_for_status()?.json().await?;
        assert_eq!(unavailable["marks"], retained["marks"]);
        assert_eq!(unavailable["handoff"]["targets"], json!([]));
        let restored: Value = post(&json!({
            "dataset":dataset,"command":"00000000-0000-0000-0000-000000000002",
            "revision":1,"excluded":false,"color":"white","movement":"e2e4","target":"evans","route":route
        })).await?.error_for_status()?.json().await?;
        assert_eq!(restored["revision"], 2);
        let replayed: Value = post(&mark).await?.error_for_status()?.json().await?;
        assert_eq!(replayed, accepted);
        let final_page: Value = get().send().await?.error_for_status()?.json().await?;
        assert_eq!(final_page["marks"], json!([]));
        assert_eq!(final_page["revision"], 2);
        let ordinary: Value = client.get(&endpoint).query(&[("dataset", &dataset)])
            .send().await?.error_for_status()?.json().await?;
        assert!(ordinary.get("handoff").is_none());
        assert_eq!(
            db.query_row("SELECT count(*) FROM coverage_exclusion_receipt", [], |row| row.get::<_, i64>(0))?,
            2
        );
        Ok(())
    }.await;
    drop(report_reader);
    server.abort();
    run
}

#[test]
fn handoff_checks_published_replies_at_the_disclosed_learner_decision() -> Result<()> {
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("mark-responses.sqlite");
    let mut db = Database::init(&path)?;
    let database = db::dataset(&db)?;
    let book = |name: &str, color: &str, pgn: &str, start_at| {
        catalog::save_opening(&db, &catalog::OpeningInput {
            name: name.into(), color: color.into(), start_at,
            route: chess::parse_gap_pgn(pgn)?.main,
        }, None)
    };
    let slav = book("Slav", "black", "1. d4 d5 2. c4 c6", 1)?;
    let sicilian = book("Sicilian", "black", "1. e4 c5", 1)?;
    // A real saved reply to c4 for the other learner color is irrelevant.
    book("English", "white", "1. c4 e5 2. Nc3", 0)?;
    let route = chess::Route { fen: super::super::STARTING_FEN.into(), moves: Vec::new() };
    let request = |movement: &str, scope: &str| Query {
        dataset: database.clone(), offset: 0,
        handoff: Some(json!({"color":"black","target":scope,"movement":movement,"route":route}).to_string()),
    };
    // The real projection may use only the addressed coverage, catalog and
    // variant capabilities. Preparation on a fresh connection observes every read.
    let denied = Arc::new(AtomicUsize::new(0));
    let observed = denied.clone();
    let mut reader = Database::open(&path)?;
    reader.authorizer(Some(move |context: rusqlite::hooks::AuthContext<'_>| match context.action {
        AuthAction::Read { table_name, .. } if matches!(table_name,
            "metadata" | "coverage_exclusion" | "coverage_exclusion_revision" | "repertoire_choices"
            | "opening_variant" | "opening_variant_position" | "opening_variant_line"
            | "active_opening_position" | "opening_catalog_head" | "opening_catalog_reply" | "cards"
        ) => Authorization::Allow,
        AuthAction::Select | AuthAction::Function { .. } | AuthAction::Transaction { .. } => Authorization::Allow,
        _ => { observed.fetch_add(1, Ordering::Relaxed); Authorization::Deny }
    }));
    let e4 = page(&mut reader, request("e2e4", &slav), |_| Ok(vec![]), &|| false)?;
    assert_eq!(e4["handoff"]["label"], "1.e4");
    let covered = json!({"status":"ready","complete":true,"replies":[
        {"target":sicilian,"san":"c5","outside":false,"affected":true}
    ]});
    assert_eq!(e4["handoff"]["responses"], covered);
    let c4 = page(&mut reader, request("c2c4", &slav), |_| Ok(vec![]), &|| false)?;
    assert_eq!(c4["handoff"]["responses"], json!({"status":"ready","complete":true,"replies":[]}));

    let play = chess::parse_gap_pgn("1. e4")?.main;
    let protected = page(&mut reader, request("e2e4", &slav), |_| {
        let route = chess::parse_gap_pgn("1. e4")?.main;
        Ok(vec![chess::position_id(&chess::board_at(&route, 1)?)])
    }, &|| false)?;
    assert_eq!(protected["handoff"]["responses"], json!({"status":"withheld"}));
    assert_eq!(protected["handoff"]["label"], "1.e4");

    let mut mark = Command {
        dataset: database.clone(), command: "00000000-0000-0000-0000-000000000001".into(),
        revision: 0, excluded: true, mark: Mark {
            color: "black".into(), movement: "e2e4".into(), target: slav.clone(), route: route.clone(),
        },
    };
    change(&mut db, &mark, |_| Ok(vec![]))?;
    let scoped = page(&mut reader, request("e2e4", &slav), |_| Ok(vec![]), &|| false)?;
    assert_eq!(scoped["handoff"]["responses"], covered, "a Slav mark leaves the Sicilian reply available");

    mark.revision = 1;
    mark.command = "00000000-0000-0000-0000-000000000002".into();
    mark.mark.movement = "c7c5".into();
    mark.mark.target = sicilian.clone();
    mark.mark.route = play;
    change(&mut db, &mark, |_| Ok(vec![]))?;
    let excluded = page(&mut reader, request("e2e4", &slav), |_| Ok(vec![]), &|| false)?;
    assert_eq!(excluded["handoff"]["responses"]["replies"][0]["outside"], true);

    db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES('linked',?1,'black','Linked')", [&sicilian])?;
    let incomplete = page(&mut reader, request("e2e4", &slav), |_| Ok(vec![]), &|| false)?;
    assert_eq!(incomplete["handoff"]["responses"]["complete"], false);
    let absent = page(&mut reader, request("c2c4", &slav), |_| Ok(vec![]), &|| false)?;
    assert_eq!(absent["handoff"]["responses"]["complete"], true);
    assert_eq!(reader.total_changes(), 0);
    assert_eq!(denied.load(Ordering::Relaxed), 0);
    Ok(())
}

fn read_bounded_handoff(path: &std::path::Path, dataset: &str, mark: &Mark) -> Result<Value> {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let mut reader = Database::open(path)?;
    let denied = Arc::new(AtomicUsize::new(0));
    let observed = denied.clone();
    reader.authorizer(Some(
        move |context: rusqlite::hooks::AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name: "opening_variant_line",
                column_name: "variant" | "id" | "archived",
                ..
            }
            | AuthAction::Select
            | AuthAction::Function { .. }
            | AuthAction::Transaction { .. } => Authorization::Allow,
            AuthAction::Read { table_name, .. }
                if matches!(
                    table_name,
                    "metadata"
                        | "coverage_exclusion"
                        | "coverage_exclusion_revision"
                        | "repertoire_choices"
                        | "opening_variant"
                        | "opening_variant_position"
                        | "active_opening_position"
                        | "opening_catalog_head"
                        | "opening_catalog_reply"
                        | "cards"
                ) =>
            {
                Authorization::Allow
            }
            _ => {
                observed.fetch_add(1, Ordering::Relaxed);
                Authorization::Deny
            }
        },
    ));
    const STEPS: usize = 12_000;
    let steps = Arc::new(AtomicUsize::new(0));
    let elapsed = steps.clone();
    reader.progress_handler(
        100,
        Some(move || elapsed.fetch_add(100, Ordering::Relaxed) + 100 >= STEPS),
    );
    let view = page(
        &mut reader,
        Query {
            dataset: dataset.into(),
            offset: 0,
            handoff: Some(serde_json::to_string(mark)?),
        },
        |_| Ok(vec![]),
        &|| false,
    )?;
    assert!(steps.load(Ordering::Relaxed) < STEPS);
    assert_eq!(reader.total_changes(), 0);
    assert_eq!(denied.load(Ordering::Relaxed), 0);
    Ok(view["handoff"].clone())
}

#[test]
fn handoff_respects_earlier_marks_on_the_exact_route() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("earlier-marks.sqlite");
    let mut db = Database::init(&path)?;
    let dataset = db::dataset(&db)?;
    let save = |name: &str, pgn: &str| {
        catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: name.into(),
                color: "black".into(),
                start_at: 1,
                route: chess::parse_gap_pgn(pgn)?.main,
            },
            None,
        )
    };
    let sicilian = save("Sicilian", "1. e4 c5 2. Nf3 d6")?;
    let alternate = save("Alternate Sicilian", "1. Nf3 c5 2. e4 Nc6")?;
    let addressed = |pgn: &str, movement: &str| -> Result<Mark> {
        Ok(Mark {
            color: "black".into(),
            target: alternate.clone(),
            movement: movement.into(),
            route: chess::parse_gap_pgn(pgn)?.main,
        })
    };
    let exact = addressed("1. e4 c5", "g1f3")?;
    let transposed = addressed("1. Nf3 c5", "e2e4")?;
    let exact_reply = addressed("1. e4 c5 2. Nf3", "b8c6")?;
    let mut live = read_bounded_handoff(&path, &dataset, &exact)?["responses"].clone();
    assert_eq!(live["complete"], true);
    assert_eq!(
        read_bounded_handoff(&path, &dataset, &transposed)?["responses"],
        live
    );
    let mut mark = Command {
        dataset: dataset.clone(),
        command: "00000000-0000-0000-0000-000000000001".into(),
        revision: 0,
        excluded: true,
        mark: Mark {
            color: "black".into(),
            movement: "e2e4".into(),
            target: sicilian.clone(),
            route: chess::Route {
                fen: exact.route.fen.clone(),
                moves: vec![],
            },
        },
    };
    change(&mut db, &mark, |_| Ok(vec![]))?;
    mark.revision = 1;
    mark.command = "00000000-0000-0000-0000-000000000002".into();
    mark.mark.target.clear();
    mark.mark.movement = "d2d4".into(); // A global mark on a different root move.
    change(&mut db, &mark, |_| Ok(vec![]))?;
    db.execute(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<?1)
             INSERT INTO coverage_exclusion
             SELECT 'black', printf('off-route-%d',i),'e2e4','',?2,1,1 FROM n",
        (MAX_MARKS - 2, serde_json::to_string(&mark.mark.route)?),
    )?;

    assert_eq!(
        read_bounded_handoff(&path, &dataset, &transposed)?["responses"],
        live
    );
    let saved = live["replies"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|reply| reply["target"] == sicilian)
        .unwrap();
    assert_eq!(saved["san"], "d6");
    assert_eq!(saved["outside"], false);
    saved["outside"] = json!(true);
    assert_eq!(
        read_bounded_handoff(&path, &dataset, &exact)?["responses"],
        live
    );
    live["replies"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|reply| reply["target"] == sicilian)
        .unwrap()["affected"] = json!(false);
    assert_eq!(
        read_bounded_handoff(&path, &dataset, &exact_reply)?["responses"],
        live
    );
    Ok(())
}

#[test]
fn handoff_predicts_marks_on_repeated_learner_edges() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("repeated-learner-edge.sqlite");
    let mut db = Database::init(&path)?;
    let dataset = db::dataset(&db)?;
    let italian = catalog::save_opening(
        &db,
        &catalog::OpeningInput {
            name: "Italian".into(),
            color: "white".into(),
            start_at: 0,
            route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Bc4")?.main,
        },
        None,
    )?;
    let lead_in = chess::parse_gap_pgn("1. Nf3 Nf6 2. Ng1 Ng8")?.main;
    for (revision, movement, affected) in [(0, "b1c3", false), (1, "g1f3", true)] {
        let command = Command {
            dataset: dataset.clone(),
            command: format!("00000000-0000-0000-0000-{:012}", revision + 1),
            revision,
            excluded: true,
            mark: Mark {
                color: "white".into(),
                movement: movement.into(),
                target: italian.clone(),
                route: lead_in.clone(),
            },
        };
        let before = read_bounded_handoff(&path, &dataset, &command.mark)?;
        assert_eq!(
            before["responses"],
            json!({"status":"ready","complete":true,"replies":[
                {"target":italian,"san":"e4","outside":false,"affected":affected}
            ]}),
            "preview for {movement}"
        );
        let receipt = change(&mut db, &command, |_| Ok(vec![]))?;
        assert_eq!(receipt["revision"], revision + 1);
        let after = read_bounded_handoff(&path, &dataset, &command.mark)?;
        assert_eq!(
            after["responses"]["replies"][0]["outside"],
            before["responses"]["replies"][0]["affected"],
            "saved scope matches preview for {movement}"
        );
    }
    Ok(())
}

#[test]
fn handoff_reports_incomplete_for_unpickable_retained_scopes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("retained-scopes.sqlite");
    let db = Database::init(&path)?;
    let dataset = db::dataset(&db)?;
    let slav = catalog::save_opening(
        &db,
        &catalog::OpeningInput {
            name: "Slav".into(),
            color: "black".into(),
            start_at: 1,
            route: chess::parse_gap_pgn("1. d4 d5 2. c4 c6")?.main,
        },
        None,
    )?;
    let white = catalog::save_opening(
        &db,
        &catalog::OpeningInput {
            name: "Italian".into(),
            color: "white".into(),
            start_at: 0,
            route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Bc4")?.main,
        },
        None,
    )?;
    let limit = "é".repeat(MAX_TARGET_BYTES / 2);
    db.execute("INSERT INTO repertoire_choices(repertoire_id,color,example_line) VALUES(?1,'black','At limit')", [&limit])?;
    db.execute(
        "INSERT INTO opening_variant(id,base,color,name) VALUES(?1,?2,'white','At limit')",
        (&limit, &white),
    )?;
    let c4 = Mark {
        color: "black".into(),
        movement: "c2c4".into(),
        target: slav,
        route: chess::Route {
            fen: super::super::STARTING_FEN.into(),
            moves: vec![],
        },
    };
    let nf6 = Mark {
        color: "white".into(),
        movement: "g8f6".into(),
        target: white.clone(),
        route: chess::parse_gap_pgn("1. e4 e5 2. Bc4")?.main,
    };
    let black_before = read_bounded_handoff(&path, &dataset, &c4)?;
    let white_before = read_bounded_handoff(&path, &dataset, &nf6)?;
    let absent = json!({"status":"ready","complete":true,"replies":[]});
    for view in [&black_before, &white_before] {
        assert!(
            view["targets"]
                .as_array()
                .unwrap()
                .iter()
                .any(|target| target["id"] == limit)
        );
    }
    assert_eq!(black_before["responses"], absent);
    assert_eq!(white_before["responses"], absent);

    // The address exceeds the mark limit in bytes even though it has fewer characters.
    let long = "é".repeat(MAX_TARGET_BYTES / 2 + 1);
    let reply = chess::parse_gap_pgn("1. c4 e5")?.main;
    catalog::save_opening(
        &db,
        &catalog::OpeningInput {
            name: "Retained Black".into(),
            color: "black".into(),
            start_at: 1,
            route: reply.clone(),
        },
        Some(&long),
    )?;
    assert_eq!(
        catalog::coverage_reply_move(
            &db,
            &long,
            "black",
            &chess::position_id(&chess::board_at(&reply, 1)?)
        )?,
        Some("e7e5".into())
    );
    db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES(?1,?2,'white','Retained White')", (&long, &white))?;
    let reply = chess::parse_gap_pgn("1. e4 e5 2. Bc4 Nf6 3. d3")?.main;
    let position = chess::position_id(&chess::board_at(&reply, 4)?);
    let (line, _) = opening_variants::prepare_line(
        &db,
        &white,
        "white",
        &long,
        opening_variants::Line {
            route: reply,
            start_at: 2,
            replaces: true,
        },
        &|| false,
    )?;
    opening_variants::insert_line(&db, &long, &line)?;
    assert!(opening_variants::has_local_coverage_address(
        &db, &long, &position
    )?);
    let black = read_bounded_handoff(&path, &dataset, &c4)?;
    let white = read_bounded_handoff(&path, &dataset, &nf6)?;
    let incomplete = json!({"status":"ready","complete":false,"replies":[]});
    assert_eq!(black["targets"], black_before["targets"]);
    assert_eq!(white["targets"], white_before["targets"]);
    assert_eq!(
        [&black["responses"], &white["responses"]],
        [&incomplete, &incomplete]
    );
    Ok(())
}

#[test]
fn marked_page_uses_addressed_marks_labels_and_disclosure_only() -> Result<()> {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("outside.sqlite");
    let mut db = Database::init(&path)?;
    db.execute(
        "INSERT INTO repertoire_choices(repertoire_id,color,example_line) VALUES('active','white','Italian')",
        [],
    )?;
    let route = chess::Route {
        fen: super::super::STARTING_FEN.into(),
        moves: vec![],
    };
    let dataset = db::dataset(&db)?;
    change(
        &mut db,
        &Command {
            dataset: dataset.clone(),
            command: "00000000-0000-0000-0000-000000000001".into(),
            revision: 0,
            excluded: true,
            mark: Mark {
                color: "white".into(),
                movement: "e2e4".into(),
                target: "active".into(),
                route,
            },
        },
        |_| Ok(vec![]),
    )?;
    db.execute(
        "UPDATE repertoire_choices SET example_line=CAST(x'ff' AS TEXT) WHERE repertoire_id='active'",
        [],
    )?;
    drop(db);
    // Fresh statement preparation checks reads and writes at the actual projection.
    let mut db = Database::open(&path)?;
    let denied = Arc::new(AtomicUsize::new(0));
    let attempts = denied.clone();
    db.authorizer(Some(
        move |context: rusqlite::hooks::AuthContext<'_>| match context.action {
            AuthAction::Read { table_name, .. }
                if matches!(
                    table_name,
                    "metadata"
                        | "coverage_exclusion"
                        | "coverage_exclusion_revision"
                        | "repertoire_choices"
                        | "opening_variant"
                ) =>
            {
                Authorization::Allow
            }
            AuthAction::Select
            | AuthAction::Function { .. }
            | AuthAction::Transaction { .. } => Authorization::Allow,
            _ => {
                attempts.fetch_add(1, Ordering::Relaxed);
                Authorization::Deny
            }
        },
    ));
    let query = || Query {
        dataset: dataset.clone(),
        offset: 0,
        handoff: None,
    };
    let visible = page(&mut db, query(), |_| Ok(vec![]), &|| false)?;
    assert_eq!(visible["marks"][0]["target"], "active");
    assert_eq!(visible["marks"][0]["target_name"], Value::Null);
    assert!(visible.get("handoff").is_none());
    let withheld = page(
        &mut db,
        query(),
        |_| {
            Ok(vec![chess::position_id(&chess::position(
                super::super::STARTING_FEN,
            )?)])
        },
        &|| false,
    )?;
    assert_eq!(withheld["marks"], json!([null]));
    assert_eq!(withheld["revision"], visible["revision"]);
    assert_eq!(denied.load(Ordering::Relaxed), 0);
    assert_eq!(db.total_changes(), 0);
    Ok(())
}

async fn assert_terminal(error: anyhow::Error, message: &str) -> Result<()> {
    let response = ApiError(error).into_response();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
    assert_eq!(body, json!({"code":"coverage_exclusion_rejected","error":message}));
    Ok(())
}

#[tokio::test]
async fn terminal_mark_rejections_release_capacity_without_losing_receipts() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = crate::Database::init(&dir.path().join("coverage.sqlite"))?;
    let safe = |_: &Connection| Ok(vec![]);
    let unavailable = |_: &Connection| anyhow::bail!("Disclosure must not run during replay");
    let route = chess::Route { fen: super::super::STARTING_FEN.into(), moves: vec![] };
    let position = chess::position_id(&chess::position(&route.fen)?);
    db.execute(
        "WITH RECURSIVE marks(i) AS (
                SELECT 1 UNION ALL SELECT i+1 FROM marks WHERE i<?1
             ) INSERT INTO coverage_exclusion
             SELECT 'white',?2,'e2e4','retained-'||i,?3,1,1 FROM marks",
        (MAX_MARKS - 1, &position, serde_json::to_string(&route)?),
    )?;
    db.execute("UPDATE coverage_exclusion_revision SET revision=1", [])?;
    let mut command = Command {
        dataset: db::dataset(&db)?,
        command: "00000000-0000-0000-0000-000000000001".into(),
        revision: 1,
        excluded: true,
        mark: Mark { color: "white".into(), movement: "e2e4".into(), target: String::new(), route },
    };
    let accepted = change(&mut db, &command, safe)?;
    assert_eq!(accepted["revision"], 2);
    let saturated = db.total_changes();
    assert_eq!(change(&mut db, &command, unavailable)?, accepted);
    command.command = "00000000-0000-0000-0000-000000000002".into();
    command.revision = 2;
    command.mark.movement = "d2d4".into();
    assert_terminal(change(&mut db, &command, safe).unwrap_err(),
        "Restore an existing mark before adding another.").await?;

    command.mark.target = "retained-1".into();
    db.authorizer(Some(|context: rusqlite::hooks::AuthContext<'_>| match context.action {
        AuthAction::Read { table_name: "repertoire_choices", .. } => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    let failed_read = change(&mut db, &command, safe).unwrap_err();
    assert!(failed_read.is::<rusqlite::Error>());
    assert_eq!(ApiError(failed_read).into_response().status(), StatusCode::INTERNAL_SERVER_ERROR);
    db.authorizer(None::<fn(rusqlite::hooks::AuthContext<'_>) -> Authorization>);
    assert_terminal(change(&mut db, &command, safe).unwrap_err(),
        "The selected repertoire is no longer available.").await?;
    command.mark.movement = "e2e5".into();
    assert_terminal(change(&mut db, &command, safe).unwrap_err(), "Invalid coverage edge.").await?;
    let late = chess::parse_gap_pgn("1. Nf3 Nf6 2. Ng1 Ng8 3. Nf3 Nf6 4. Ng1 Ng8 5. Nf3 Nf6 6. Ng1 Ng8 7. Nf3 Nf6 8. Ng1 Ng8 9. Nf3 Nf6 10. Ng1")?.main;
    let root = std::mem::replace(&mut command.mark.route, late);
    command.mark.movement = "f6g8".into();
    assert_terminal(change(&mut db, &command, safe).unwrap_err(), "The move is after the coverage horizon.").await?;
    command.mark.route = root;
    assert_eq!(revision(&db)?, 2);
    assert_eq!(db.total_changes(), saturated);

    command.command = "00000000-0000-0000-0000-000000000003".into();
    command.excluded = false;
    command.mark.movement = "e2e4".into();
    assert_eq!(change(&mut db, &command, safe)?["revision"], 3);
    assert_eq!(capture(&db, &|| false)?.len(), MAX_MARKS - 1);
    command.command = "00000000-0000-0000-0000-000000000004".into();
    command.revision = 3;
    command.excluded = true;
    command.mark.target.clear();
    command.mark.movement = "d2d4".into();
    assert_eq!(change(&mut db, &command, safe)?["revision"], 4);
    assert_eq!(capture(&db, &|| false)?.len(), MAX_MARKS);

    command.command = "00000000-0000-0000-0000-000000000005".into();
    command.revision = 4;
    db.execute("INSERT INTO coverage_exclusion_receipt VALUES(?1,'{}')", [&command.command])?;
    let corrupt = ApiError(change(&mut db, &command, safe).unwrap_err()).into_response();
    assert_eq!(corrupt.status(), StatusCode::BAD_REQUEST);
    let body: Value = serde_json::from_slice(&to_bytes(corrupt.into_body(), 4096).await?)?;
    assert!(body.get("code").is_none());
    Ok(())
}

#[test]
fn schema_87_and_coverage_receipts_preserve_opening_and_study_ownership() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("predecessor.sqlite");
    let predecessor = crate::Database::predecessor(&path, 87)?;
    let dataset = db::dataset(&predecessor)?;
    let repertoires = crate::catalog::save_opening(
        &predecessor,
        &catalog::OpeningInput {
            name: "Sicilian".into(),
            color: "black".into(),
            route: chess::parse_gap_pgn("1. e4 c5")?.main,
            start_at: 1,
        },
        None,
    )?;
    let variant_route = chess::parse_gap_pgn("1. e4 e5")?.main;
    let variant_position = chess::position_id(&chess::board_at(&variant_route, 1)?);
    predecessor.execute("INSERT INTO opening_variant(id,base,color,name) VALUES('retained',?1,'black','Retained')", [&repertoires])?;
    predecessor.execute(
        "INSERT INTO opening_variant_line(variant,id,route,start_at,replaces) VALUES('retained','line',?1,1,1)",
        [serde_json::to_string(&variant_route)?],
    )?;
    drop(predecessor);
    crate::Database::migrate_games(&path)?;
    let mut db = crate::Database::init(&path)?;
    assert!(crate::opening_variants::has_local_coverage_address(
        &db,
        "retained",
        &variant_position
    )?);
    let current_book = crate::opening_book::revision(&db)?;
    assert_eq!(db::dataset(&db)?, dataset);
    assert_eq!(db::Database::version(&db)?, db::SCHEMA);
    db.authorizer(Some(
        move |context: rusqlite::hooks::AuthContext<'_>| match context.action {
            AuthAction::Read { table_name, .. }
                if matches!(
                    table_name,
                    "learning"
                        | "opening_variant_line"
                        | "cards"
                        | "study_work"
                        | "daily_clock"
                        | "games"
                ) =>
            {
                Authorization::Deny
            }
            AuthAction::Insert { table_name }
            | AuthAction::Delete { table_name }
            | AuthAction::Update { table_name, .. }
                if !matches!(
                    table_name,
                    "coverage_exclusion"
                        | "coverage_exclusion_receipt"
                        | "coverage_exclusion_revision"
                ) =>
            {
                Authorization::Deny
            }
            _ => Authorization::Allow,
        },
    ));
    let mark = Mark {
        color: "black".into(),
        movement: "c7c5".into(),
        target: repertoires,
        route: chess::parse_gap_pgn("1. e4")?.main,
    };
    let mut command = Command {
        dataset,
        command: "00000000-0000-0000-0000-000000000001".into(),
        revision: 0,
        excluded: true,
        mark,
    };
    let safe = |_: &Connection| Ok(vec![]);
    let first = change(&mut db, &command, safe)?;
    let before = db.total_changes();
    assert_eq!(change(&mut db, &command, safe)?, first);
    assert_eq!(
        db.total_changes(),
        before,
        "replay must have zero durable effects"
    );
    command.command = "00000000-0000-0000-0000-000000000002".into();
    command.excluded = false;
    assert!(
        change(&mut db, &command, safe)
            .unwrap_err()
            .is::<catalog::Stale>()
    );
    command.revision = 1;
    assert_eq!(change(&mut db, &command, safe)?["excluded"], false);
    assert_eq!(capture(&db, &|| false)?.len(), 0);
    db.authorizer(None::<fn(rusqlite::hooks::AuthContext<'_>) -> Authorization>);
    assert_eq!(crate::opening_book::revision(&db)?, current_book);
    assert!(
        catalog::current_opening_reply(
            &db,
            &command.mark.target,
            first["position"].as_str().unwrap()
        )?
        .is_some()
    );
    Ok(())
}
