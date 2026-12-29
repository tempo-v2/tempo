use super::*;
use crate::db::Database;
use crate::{application::paste_preview as read, study_disclosure::withheld_opening_positions};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

fn input(db: &Connection, color: &str, pgn: &str) -> Result<Input> {
    let route = chess::parse_gap_pgn(pgn)?.main;
    Ok(Input {
        dataset: db::dataset(db)?,
        color: color.into(),
        fen: route.fen,
        moves: route.moves,
        practice: None,
    })
}

fn save(db: &Connection, color: &str, name: &str, pgn: &str, book: Option<&str>) -> Result<String> {
    catalog::save_opening(
        db,
        &catalog::OpeningInput {
            name: name.into(),
            color: color.into(),
            route: chess::parse_gap_pgn(pgn)?.main,
            start_at: 0,
        },
        book,
    )
}

#[test]
fn indexed_first_departure_never_grades_or_hydrates_unrelated_content() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("preview.sqlite");
    let db = Database::init(&path)?;
    let base = save(
        &db,
        "white",
        "Indian",
        "1. d4 Nf6 2. c4 g6 3. Nc3 Bg7 4. e4",
        None,
    )?;
    save(
        &db,
        "white",
        "Transposition",
        "1. d4 g6 2. c4 Nf6 3. Nc3",
        Some(&base),
    )?;
    let lookup = |pgn: &str, withheld: &[String], poison: bool| -> Result<Preview> {
        let game = input(&db, "white", pgn)?;
        let reader = Database::read(&path)?;
        reader.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read {
                table_name:
                    "repertoire_choices"
                    | "opening_catalog_head"
                    | "opening_catalog_line"
                    | "opening_line_edge"
                    | "opening_catalog_reply"
                    | "cards"
                    | "active_opening_position",
                ..
            }
            | AuthAction::Function { .. }
            | AuthAction::Select => Authorization::Allow,
            _ => Authorization::Deny,
        }));
        reader.progress_handler(100_000, Some(|| true));
        if poison {
            reader.prepare("SELECT route FROM openings")?;
        }
        let view = compare(&reader, game, 1, &Branches::default(), withheld, &|| false)?;
        assert_eq!(reader.total_changes(), 0);
        Ok(view)
    };
    let setup = catalog::save_opening(
        &db,
        &catalog::OpeningInput {
            name: "Setup".into(),
            color: "white".into(),
            route: chess::parse_gap_pgn("1. e4 e5 2. Nf3")?.main,
            start_at: 2,
        },
        None,
    )?;
    // The old early return would veto the independent d4 reply.
    let root = chess::position_id(&chess::position("")?);
    assert!(catalog::coverage_reply_move(&db, &setup, "white", &root)?.is_none());
    assert!(!opening_edges::support(&db, &setup, "white", &root, Some("e2e4"), 1)?.is_empty());
    assert_eq!(lookup("1. c4", &[], false)?.kind, Kind::Miss);
    let mut game = input(&db, "white", "1. c4")?;
    game.practice = Some(Practice {
        revision: lookup("1. c4", &[], false)?.revision,
        ply: 0,
        movement: None,
    });
    let shown = compare(&db, game, 1, &Branches::default(), &[], &|| false)?;
    assert_eq!(shown.answers, ["d2d4"]);
    let transposed = "1. d4 g6 2. c4 Nf6 3. Nc3 Bg7 4. e4";
    assert!(lookup(transposed, &[], true).is_err());
    assert_eq!(lookup(transposed, &[], false)?.kind, Kind::Covered);
    let miss = lookup("1. d4 g6 2. c4 Nf6 3. Nc3 Bg7 4. Nf3 d6", &[], false)?;
    assert_eq!(
        (miss.kind, miss.ply, miss.answers),
        (Kind::Miss, 6, Vec::<String>::new())
    );
    for (pgn, ply) in [
        ("1. d4 d5 2. c4", 1),
        ("1. d4 Nf6 2. c4 g6 3. Nc3 Bg7 4. e4 d6", 7),
    ] {
        let gap = lookup(pgn, &[], false)?;
        assert_eq!((gap.kind, gap.ply), (Kind::Gap, ply));
    }
    let hidden = lookup("1. e4", &[chess::position_id(&chess::position("")?)], false)?;
    assert_eq!(hidden.kind, Kind::Unavailable);
    assert!(hidden.answers.is_empty());
    Ok(())
}

fn cold_rejoin_uses_position_edges_without_named_witnesses() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rejoin.sqlite");
    let db = Database::init(&path)?;
    let base = save(&db, "white", "Knight", "1. Nf3 d5 2. g3", None)?;
    save(
        &db,
        "white",
        "Retained",
        "1. Nf3 Nf6 2. d4 d5 3. g3 e6 4. Bg2",
        Some(&base),
    )?;
    db.execute(
        "INSERT INTO opening_variant(id,base,color,name) VALUES('rejoin',?1,'white','Rejoin')",
        [&base],
    )?;
    opening_variants::insert_line(
        &db,
        "rejoin",
        &opening_variants::Line {
            route: chess::parse_gap_pgn("1. Nf3 d5 2. d4 Nf6 3. g3")?.main,
            start_at: 2,
            replaces: true,
        },
    )?;
    let restricted = || -> Result<Connection> {
        let reader = Database::read(&path)?;
        reader.authorizer(Some(|event: AuthContext<'_>| match event.action {
            AuthAction::Read {
                table_name: "openings",
                column_name: "start_at",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        Ok(reader)
    };
    // The path visitor needs the inherited witness on this exact rejoin.
    let original =
        opening_variants::visit_book_routes(&restricted()?, &|| false, |_, _, _, _| Ok(()))
            .unwrap_err();
    assert!(
        original.to_string().contains("openings.start_at"),
        "{original:#}"
    );
    let reader = restricted()?;
    let game = input(&db, "white", "1. Nf3 d5 2. d4 Nf6 3. g3 e6 4. Bg2")?;
    let Lookup::Cold(basis, game) = snapshot(
        &reader,
        path.clone(),
        game,
        None,
        withheld_opening_positions,
        &|| false,
    )?
    else {
        panic!("expected cold preparation")
    };
    let ready = prepare(&reader, basis, &|| false)?;
    let Lookup::Complete(view) = snapshot(
        &reader,
        path,
        game,
        Some(ready),
        withheld_opening_positions,
        &|| false,
    )?
    else {
        panic!("expected prepared result")
    };
    assert_eq!(view.kind, Kind::Covered);
    Ok(())
}

#[tokio::test]
async fn linked_choices_and_revision_through_real_read() -> Result<()> {
    // Serialize cold fixtures that exercise the single prepared-book cache.
    cold_rejoin_uses_position_edges_without_named_witnesses()?;
    use axum::body::to_bytes;
    use serde_json::{Value, json};
    let dir = tempfile::tempdir()?;
    let setup_path = dir.path().join("setup.sqlite");
    let setup_db = Database::init(&setup_path)?;
    let base = catalog::save_opening(
        &setup_db,
        &catalog::OpeningInput {
            name: "Approach".into(),
            color: "white".into(),
            route: chess::parse_gap_pgn("1. e4 e5 2. Nf3")?.main,
            start_at: 2,
        },
        None,
    )?;
    save(&setup_db, "white", "Independent", "1. d4", None)?;
    let preview = |pgn: &str, practice: Option<Practice>| {
        let game = input(&setup_db, "white", pgn);
        let path = setup_path.clone();
        async move {
            let mut game = game?;
            game.practice = practice;
            let response = read(path, game, Instant::now())
                .await
                .map_err(|err| err.0)?;
            Ok::<Value, anyhow::Error>(serde_json::from_slice(
                &to_bytes(response.into_body(), 16_384).await?,
            )?)
        }
    };
    for linked in [false, true] {
        if linked {
            setup_db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES('bishop',?1,'white','Bishop')",[&base])?;
            opening_variants::insert_line(
                &setup_db,
                "bishop",
                &opening_variants::Line {
                    route: chess::parse_gap_pgn("1. e4 e5 2. Bc4")?.main,
                    start_at: 2,
                    replaces: true,
                },
            )?;
        }
        let miss = preview("1. c4", None).await?;
        assert_eq!(miss["kind"], "miss");
        for movement in [None, Some("e2e4")] {
            let shown = preview(
                "1. c4",
                Some(Practice {
                    revision: miss["revision"].as_str().unwrap().into(),
                    ply: 0,
                    movement: movement.map(str::to_owned),
                }),
            )
            .await?;
            assert_eq!(
                shown["answers"],
                if movement.is_none() {
                    json!(["d2d4"])
                } else {
                    json!([])
                }
            );
        }
        if linked {
            // Negative control: treating the setup edge as a reply
            // would accept e4 in the very same consumer.
            let mut bad = Branches::default();
            let root = chess::position_id(&chess::position("")?);
            bad.replies.entry(root).or_default().insert("e2e4".into());
            let mut probe = input(&setup_db, "white", "1. c4")?;
            probe.practice = Some(Practice {
                revision: miss["revision"].as_str().unwrap().into(),
                ply: 0,
                movement: Some("e2e4".into()),
            });
            let leaked = compare(
                &setup_db,
                probe,
                opening_book::game_revision(&setup_db)?,
                &bad,
                &[],
                &|| false,
            )?;
            assert!(leaked.answers.contains(&"e2e4".to_owned()));
        }
        let bishop = preview("1. e4 e5 2. Bc4", None).await?;
        assert_eq!(bishop["kind"], if linked { "covered" } else { "miss" });
        if !linked {
            assert_eq!(bishop["ply"], 2);
        }
    }
    let path = dir.path().join("linked.sqlite");
    let db = Database::init(&path)?;
    let base = save(&db, "black", "Sicilian", "1. e4 c5", None)?;
    let request = |pgn: &str, practice: Option<Practice>| {
        let path = path.clone();
        let game = input(&db, "black", pgn);
        async move {
            let mut game = game?;
            game.practice = practice;
            let response = read(path, game, Instant::now())
                .await
                .map_err(|error| error.0)?;
            let bytes = to_bytes(response.into_body(), 16_384).await?;
            Ok::<Value, anyhow::Error>(serde_json::from_slice(&bytes)?)
        }
    };
    let lookup = |pgn: &str| request(pgn, None);
    let held = Reader::PasteBranches.slot().try_acquire()?;
    let first = lookup("1. e4 e5").await?;
    drop(held);
    assert_eq!(first["answers"], json!([]));
    assert_eq!(first["kind"], "miss");
    db.execute(
        "INSERT INTO opening_variant(id,base,color,name) VALUES('linked',?1,'black','Classical')",
        [&base],
    )?;
    opening_variants::insert_line(
        &db,
        "linked",
        &opening_variants::Line {
            route: chess::parse_gap_pgn("1. e4 e5")?.main,
            start_at: 1,
            replaces: true,
        },
    )?;
    let next = lookup("1. e4 e5").await?;
    assert_ne!(first["revision"], next["revision"]);
    assert_eq!(next["kind"], "covered");
    let _busy = Reader::PasteBranches.slot().try_acquire()?;
    let alternatives = lookup("1. e4 c6").await?;
    assert_eq!(alternatives["answers"], json!([]));
    let practice = |basis: &Value, ply: usize, movement: Option<&str>| {
        request(
            "1. e4 c6",
            Some(Practice {
                revision: basis["revision"].as_str().unwrap().into(),
                ply,
                movement: movement.map(str::to_owned),
            }),
        )
    };
    let wrong = practice(&alternatives, 1, Some("c7c6")).await?;
    assert_eq!(wrong["kind"], "miss");
    assert_eq!(wrong["answers"], json!([]));
    for movement in [Some("e7e5"), Some("c7c5"), None] {
        let shown = practice(&alternatives, 1, movement).await?;
        assert_eq!(shown["answers"], json!(["c7c5", "e7e5"]));
    }
    for (basis, ply) in [(&first, 1), (&alternatives, 0)] {
        let stale = practice(basis, ply, None).await?;
        assert_eq!(stale["kind"], "unavailable");
        assert_eq!(stale["answers"], json!([]));
    }
    assert!(serde_json::from_value::<Practice>(json!({"revision":"1","ply":1})).is_err());
    assert!(
        serde_json::from_value::<Practice>(json!({"revision":"1","ply":1,"movement":null})).is_ok()
    );
    let gap = lookup("1. e4 c5 2. Nf3").await?;
    assert_eq!(gap["kind"], "gap");
    assert_eq!(gap["ply"], 2);
    drop(_busy);

    // A cold White lookup must never decode a Black route. The original
    // all-color visitor is the controlled negative against this poison.
    let white = save(&db, "white", "King pawn", "1. e4", None)?;
    db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES('white-alt',?1,'white','Queen pawn')",[&white])?;
    opening_variants::insert_line(
        &db,
        "white-alt",
        &opening_variants::Line {
            route: chess::parse_gap_pgn("1. d4")?.main,
            start_at: 0,
            replaces: true,
        },
    )?;
    assert_eq!(
        db.execute(
            "UPDATE opening_variant_line SET route='!' WHERE variant='linked'",
            []
        )?,
        1
    );
    assert!(opening_variants::visit_book_routes(&db, &|| false, |_, _, _, _| Ok(())).is_err());
    let expired = read(
        path.clone(),
        input(&db, "white", "1. d4")?,
        Instant::now() - Duration::from_secs(4),
    )
    .await;
    assert!(matches!(expired, Err(ApiError(error)) if error.is::<Unavailable>()));
    let response = read(path.clone(), input(&db, "white", "1. d4")?, Instant::now())
        .await
        .map_err(|err| err.0)?;
    let view: Value = serde_json::from_slice(&to_bytes(response.into_body(), 16_384).await?)?;
    assert_eq!(view["kind"], "covered");
    // An equally fresh Black lookup must not reuse White's projection.
    let poison = lookup("1. e4 e5").await.unwrap_err();
    assert!(!poison.is::<Unavailable>(), "{poison:#}");
    // Deliver real failures from each worker at the original cutoff.
    let mut changed = input(&db, "white", "1. d4")?;
    changed.dataset.push('x');
    let timely = read(path.clone(), changed, Instant::now())
        .await
        .unwrap_err();
    assert_eq!(timely.0.to_string(), "Tempo library changed");
    let mut changed = input(&db, "white", "1. d4")?;
    changed.dataset.push('x');
    let start = Instant::now();
    let cutoff = start + Duration::from_secs(4);
    let lookup_error = read_with_clock(
        path.clone(),
        changed,
        start,
        withheld_opening_positions,
        |_| cutoff,
    )
    .await
    .unwrap_err();
    let preparation_error = read_with_clock(
        path.clone(),
        input(&db, "black", "1. e4 e5")?,
        start,
        withheld_opening_positions,
        |reader| {
            if matches!(reader, Reader::PasteBranches) {
                cutoff
            } else {
                start
            }
        },
    )
    .await
    .unwrap_err();
    assert_eq!(
        [
            lookup_error.0.is::<Unavailable>(),
            preparation_error.0.is::<Unavailable>()
        ],
        [true, true],
        "late lookup and preparation errors must be unavailable"
    );
    let mut custom = input(&db, "white", "1. e4 e5 2. Nf3")?;
    custom.fen = chess::fen(&chess::board_at(
        &chess::parse_gap_pgn("1. e4 e5")?.main,
        2,
    )?);
    custom.moves.drain(..2);
    let response = read(path.clone(), custom, Instant::now())
        .await
        .map_err(|err| err.0)?;
    let view: Value = serde_json::from_slice(&to_bytes(response.into_body(), 16_384).await?)?;
    assert_eq!(view["kind"], "unsupported");
    Ok(())
}
