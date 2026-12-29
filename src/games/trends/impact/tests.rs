use super::*;
use crate::{db, game_ir::Mainline, games::trends, tactic_worker_protocol::Side};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

fn request(db: &Connection) -> Result<Query> {
    Ok(Query {
        dataset: db::dataset(db)?,
        revision: db.query_row("SELECT revision FROM trend_head", [], |r| r.get(0))?,
        end: "2026-12-29".into(),
    })
}

#[test]
fn counts_games_once_and_denies_unrelated_reads() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("impact.db");
    let mut db = db::Database::init(&path)?;
    let tx = db.transaction()?;
    for game in ["white", "black", "draw", "missing"] {
        games::test_puzzle_game(&tx, game, Some("2026.11.30"))?;
        tx.execute(
            "UPDATE games SET learner_color=?1, outcome=?2 WHERE id=?3",
            (
                if game == "black" { "black" } else { "white" },
                if game == "draw" { "1/2-1/2" } else { "1-0" },
                game,
            ),
        )?;
        for (ply, motif) in [(0, "Fork"), (4, "Fork"), (6, "Pin")] {
            trends::record(&tx, game, ply, 2, "e2e4", Some((motif, "missed", "d2d4")))?;
            if game != "missing" {
                tx.execute("INSERT INTO missed_game_tactics VALUES(?1,?2,2,0,'e2e4','d2d4',?3,'[]',-200,200,200)",(game,ply,motif))?;
            }
        }
        trends::record(&tx, game, 8, 2, "e2e4", Some(("Pin", "missed", "d2d4")))?;
        trends::record(
            &tx,
            game,
            10,
            2,
            "e2e4",
            Some(("Mate", "equivalent", "d2d4")),
        )?;
    }
    tx.execute(
        "INSERT INTO game_review_exercise VALUES('white',0,'published','v1',NULL)",
        [],
    )?;
    tx.commit()?;
    let mut read = db::Database::read(&path)?;
    let req = request(&read)?;
    let mut stale = request(&read)?;
    stale.revision -= 1;
    read.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
        AuthAction::Read {
            table_name,
            column_name,
            ..
        } if !matches!(
            table_name,
            "metadata"
                | "trend_head"
                | "trend_daily"
                | "trend_coverage"
                | "trend_fact"
                | "trend_impact"
                | "missed_game_tactics"
                | "game_review_exercise"
        ) && !(table_name == "games"
            && matches!(column_name, "id" | "learner_color" | "outcome"))
            && !(matches!(table_name, "trend_repair" | "trend_pending") && column_name == "") =>
        {
            Authorization::Deny
        }
        AuthAction::Insert { .. } | AuthAction::Update { .. } | AuthAction::Delete { .. } => {
            Authorization::Deny
        }
        _ => Authorization::Allow,
    }));
    assert!(
        browse(&mut read, stale)
            .unwrap_err()
            .is::<RevisionChanged>()
    );
    let steps = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let measured = steps.clone();
    use std::sync::atomic::Ordering;
    read.progress_handler(
        1,
        Some(move || {
            measured.fetch_add(1, Ordering::Relaxed);
            false
        }),
    );
    let mut before = browse(&mut read, req)?;
    let small = steps.swap(0, Ordering::Relaxed);
    assert!(small > 0 && small < 10000);
    assert_eq!(before["candidates"][0]["puzzle"], "published");
    assert_eq!(before["candidates"][0]["major"], true);
    db.execute_batch("WITH RECURSIVE noise(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM noise WHERE n<10000)
        INSERT INTO games(id,white,black,learner_color,game_ir,occurrence,outcome) SELECT 'noise'||n,'w','b','white',zeroblob(8),'[null,null,null]','*' FROM noise;
        INSERT INTO trend_fact SELECT id,0,2,'e2e4','Fork','missed','d2d4',1,'2025-01-01' FROM games WHERE id LIKE 'noise%'")?;
    let req = request(&read)?;
    // Each inserted sequence advances the global revision, but no window facts.
    assert_eq!(req.revision, before["revision"].as_i64().unwrap() + 10000);
    before["revision"] = req.revision.into();
    steps.store(0, Ordering::Relaxed);
    assert_eq!(browse(&mut read, req)?, before);
    let large = steps.load(Ordering::Relaxed);
    assert!(large <= small + 100, "small {small} versus large {large}");
    eprintln!("Impact VM steps {small} before and {large} after 10,000 unrelated misses");
    read.progress_handler(0, None::<fn() -> bool>);
    assert_eq!(before["start"], "2026-11-30");
    let all = &before["rows"][0];
    assert_eq!(all["missed"], 12);
    assert_eq!(all["scored"], 9);
    assert_eq!(all["equivalent"], 4);
    assert_eq!(all["major"], 3);
    for f in ["wins", "draws", "losses"] {
        assert_eq!(all[f], 1)
    }
    assert_eq!(before["rows"][1]["major"], 3);
    assert_eq!(before["rows"][2]["average_swing"], Value::Null);
    assert_eq!(before["rows"][3]["major"], 3);
    db.execute_batch("CREATE TEMP VIEW missed_game_tactics AS SELECT * FROM main.missed_game_tactics WHERE NOT EXISTS(SELECT 1 FROM learning)")?;
    db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
        AuthAction::Read {
            table_name: "learning",
            ..
        } => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    let req = request(&db)?;
    let err = browse(&mut db, req).unwrap_err();
    assert!(
        err.to_string().contains("prohibited") || err.to_string().contains("authorized"),
        "{err:#}"
    );
    db.execute_batch("DROP VIEW temp.missed_game_tactics")?;
    let req = request(&db)?;
    assert_eq!(browse(&mut db, req)?, before);
    db.execute(
        "UPDATE missed_game_tactics SET chosen_cp=played_cp WHERE game_id='black'",
        [],
    )?;
    let req = request(&read)?;
    let after = browse(&mut read, req)?;
    assert_eq!(after["rows"][0]["major"], 2);
    assert_eq!(after["rows"][0]["losses"], 0);
    assert_eq!(after["rows"][0]["missed"], 12);
    Ok(())
}

#[test]
fn reserves_distinct_unscored_losses_and_draws_after_collisions() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("reserve"))?;
    let tx = db.transaction()?;
    // Newest ten unscored misses overlap the top scored games. One more
    // shares their puzzle. Forty scored games could otherwise fill the pool.
    for i in 0..51 {
        let game = format!("g{i:02}");
        games::test_puzzle_game(&tx, &game, Some("2026.12.01"))?;
        let outcome = if i % 2 == 0 { "0-1" } else { "1/2-1/2" };
        tx.execute("UPDATE games SET outcome=? WHERE id=?", (outcome, &game))?;
        for ply in [0, 4] {
            let scored = ply == 0;
            if (scored && i < 11) || (!scored && (11..41).contains(&i)) {
                continue;
            }
            trends::record(&tx, &game, ply, 2, "e2e4", Some(("Fork", "missed", "d2d4")))?;
            tx.execute(
                "INSERT INTO missed_game_tactics VALUES(?1,?2,2,0,'e2e4','d2d4','Fork','[]',-200,?3,?3)",
                (&game, ply, scored.then_some(200)),
            )?;
            let puzzle = if i == 10 {
                "g50-0".into()
            } else {
                format!("{game}-{ply}")
            };
            tx.execute(
                "INSERT INTO game_review_exercise VALUES(?,?,?,'v1',NULL)",
                (&game, ply, puzzle),
            )?;
        }
    }
    tx.commit()?;
    let query = request(&db)?;
    let response = browse(&mut db, query)?;
    let pool = response["candidates"].as_array().unwrap();
    assert_eq!(pool.len(), 40);
    for field in ["game", "puzzle"] {
        let ids: BTreeSet<_> = pool.iter().map(|c| c[field].as_str().unwrap()).collect();
        assert_eq!(ids.len(), 40);
    }
    let reserved: Vec<_> = pool.iter().filter(|c| c["swing"].is_null()).collect();
    assert_eq!(reserved.len(), 10);
    assert_eq!(reserved[0]["game"], "g09");
    assert_eq!(reserved[9]["game"], "g00");
    Ok(())
}

#[test]
fn retries_and_supersession_fence_late_analysis() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("repair"))?;
    let tx = db.transaction()?;
    let route = crate::chess::parse_gap_pgn("1. e4 e5 2. Nf3")?.main;
    let ir = Mainline::validate(&route)?.encode();
    for (game, day) in [("in", "2026.12.01"), ("out", "2026.08.31")] {
        games::test_puzzle_game(&tx, game, Some(day))?;
        tx.execute(
            "UPDATE games SET game_ir=?,learner_color='black',outcome='1-0' WHERE id=?",
            (&ir, game),
        )?;
        trends::record(&tx, game, 1, 2, "e7e5", Some(("Fork", "missed", "d7d5")))?;
    }
    let (work, next) = pick(&tx, 1, None)?;
    let w = work.unwrap();
    assert_eq!(w.game, "in");
    assert!(pick(&tx, 1, next)?.0.is_none());
    apply(&tx, &w, None, 1)?;
    assert!(pick(&tx, 2, None)?.0.is_none());
    assert!(pick(&tx, 122, None)?.0.is_some());
    let frame = || {
        Some(Evaluation {
            learner: Color::Black,
            engine: "test".into(),
            played: Score::Centipawns { white: 300 },
            solution: Score::Mate {
                winner: Side::Black,
                moves: 2,
            },
        })
    };
    // A previously offered score cannot apply after a date correction or
    // after a late observation made this chance a continuation.
    for change in [
        "day='2026-12-02'",
        "first=0",
        "revision=3",
        "outcome='found'",
    ] {
        tx.execute_batch(&format!(
            "SAVEPOINT changed; UPDATE trend_fact SET {change} WHERE game='in'"
        ))?;
        let before = tx.total_changes();
        apply(&tx, &w, frame(), 122)?;
        assert_eq!(before, tx.total_changes(), "{change}");
        tx.execute_batch("ROLLBACK TO changed; RELEASE changed")?;
    }
    apply(&tx, &w, frame(), 122)?;
    let changed = tx.total_changes();
    apply(&tx, &w, None, 123)?;
    assert_eq!(changed, tx.total_changes());
    assert!(pick(&tx, 124, None)?.0.is_none());
    tx.commit()?;
    let req = request(&db)?;
    let scored = browse(&mut db, req)?;
    assert_eq!(scored["rows"][0]["losses"], 1);
    let tx = db.transaction()?;
    trends::record(&tx, "in", 1, 100, "e7e5", Some(("Mate", "missed", "c7c5")))?;
    let before = tx.total_changes();
    apply(&tx, &w, frame(), 125)?;
    assert_eq!(before, tx.total_changes());
    assert!(pick(&tx, 126, None)?.0.unwrap().mate);
    tx.commit()?;
    let req = request(&db)?;
    assert_eq!(browse(&mut db, req)?["rows"][0]["scored"], 0);
    Ok(())
}
