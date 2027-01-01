//! Background qualification of exact game exchanges. Queue supplies urgency only.
//! One snapshot, one history search, then one addressed, version-fenced write.
use crate::{
    chess::{self, exchanges},
    evaluation, games, opening_engine,
    optional_read::{self, Reader},
    tactic_worker_protocol as wire,
    writer::Writer,
};
use anyhow::Result;
use chrono::Utc;
use pgn_reader::shakmaty::{Chess, Position};
use rusqlite::{Connection, OptionalExtension, params};
use std::{collections::BTreeSet, path::Path, time::Duration};
use tokio::time::Instant;

struct Work {
    dataset: String,
    card: String,
    puzzle: String,
    version: String,
    game: String,
    ply: usize,
    previous: Option<String>,
}

const PICK: &str = "SELECT c.game,c.ply,c.puzzle,c.version,s.card,x.status
 FROM game_puzzle_collection c
 JOIN game_puzzle_study s ON (s.puzzle=c.puzzle AND s.publication_version=c.version)
 OR (s.alias_puzzle=c.puzzle AND s.alias_version=c.version)
 JOIN queue_exchange_priority p ON p.card_id=s.card
 JOIN games g ON g.id=c.game
 LEFT JOIN exchange_check x ON x.card=s.card
 WHERE c.verified_motif=?1 AND s.publication_current=1 AND s.withdrawn=0
 AND (x.card IS NULL OR (x.status IN ('pending','disputed') AND x.retry<=?2)
 OR (x.status IN ('verified','rejected') AND NOT EXISTS(
 SELECT 1 FROM game_puzzle_collection source WHERE source.game=x.game AND source.ply=x.ply
 AND source.puzzle=x.puzzle AND source.version=x.version AND source.verified_motif=?1)))
 AND NOT EXISTS(SELECT 1 FROM game_tactic_cutoff_exclusions WHERE game_id=c.game)
 AND NOT EXISTS(SELECT 1 FROM retired_material_game WHERE game_id=c.game)
 ORDER BY CASE WHEN p.held_until>?4 THEN 5 WHEN p.urgent THEN 0
 WHEN p.due_at<=coalesce((SELECT cutoff FROM daily_day WHERE day=?4),?2)
 AND (p.game_recency_exempt OR p.game_played_day BETWEEN ?3 AND ?4) THEN 1
 WHEN p.due_at IS NULL AND p.game_played_day BETWEEN ?3 AND ?4 THEN 2
 WHEN p.due_at IS NOT NULL THEN 3 ELSE 4 END,
 p.due_at IS NULL,p.due_at,CASE WHEN p.due_at IS NULL AND p.game_played_day BETWEEN ?3 AND ?4 THEN p.introduction_order END,
 CASE WHEN (g.learner_color,g.outcome) IN (('white','0-1'),('black','1-0')) THEN 0
 WHEN g.outcome='1/2-1/2' THEN 1 ELSE 2 END,c.played_day DESC,c.game,c.ply LIMIT 1";

fn pick(db: &Connection, now: i64) -> Result<Option<Work>> {
    let dataset = crate::db::dataset(db)?;
    let day = crate::daily_store::day_at(now)?;
    let first = crate::daily_store::game_puzzle_start(&day)?;
    Ok(db
        .query_row(
            PICK,
            (chess::PuzzleTheme::WinningExchange.label(), now, first, day),
            |r| {
                Ok(Work {
                    dataset,
                    game: r.get(0)?,
                    ply: r.get(1)?,
                    puzzle: r.get(2)?,
                    version: r.get(3)?,
                    card: r.get(4)?,
                    previous: r.get(5)?,
                })
            },
        )
        .optional()?)
}

struct PositionCheck {
    board: Chess,
    history: wire::PositionHistory,
    played: String,
    answers: BTreeSet<String>,
}
fn hydrate(db: &Connection, w: &Work) -> Result<PositionCheck> {
    let (game, side) = games::book_game(db, &w.game)?;
    let route = game.route();
    let board = chess::board_at(&route, w.ply)?;
    let (fen,moves,branches):(String,String,String)=db.query_row("SELECT fen,moves,branches FROM lichess_versions WHERE puzzle=? AND version=? AND length(moves)+length(branches)<=65536",(&w.puzzle,&w.version),|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    anyhow::ensure!(
        board.turn() == side
            && chess::position_id(&board) == chess::position_id(&chess::position(&fen)?)
            && w.ply < route.moves.len()
    );
    #[derive(serde::Deserialize)]
    struct Branch {
        moves: Vec<String>,
    }
    let mut answers = BTreeSet::new();
    for b in serde_json::from_str::<Vec<Branch>>(&branches)?
        .into_iter()
        .chain([Branch {
            moves: serde_json::from_str(&moves)?,
        }])
    {
        answers.insert(
            b.moves
                .first()
                .ok_or_else(|| anyhow::anyhow!("empty branch"))?
                .clone(),
        );
    }
    Ok(PositionCheck {
        board,
        history: wire::PositionHistory {
            start: route.fen,
            moves: route.moves[..w.ply].to_vec(),
        },
        played: route.moves[w.ply].clone(),
        answers,
    })
}

fn qualify(
    board: &Chess,
    played: &str,
    answers: &BTreeSet<String>,
    lines: Vec<wire::ReplyLine>,
    deadline: Instant,
) -> Option<bool> {
    let roots = opening_engine::rank_roots(
        board,
        lines
            .iter()
            .map(|l| wire::Root {
                first_move: l.first_move.clone(),
                score: l.score,
            })
            .collect(),
    )
    .ok()?;
    let best = roots.first()?.score;
    let expected: BTreeSet<_> = roots
        .iter()
        .filter(|r| evaluation::equivalent(best, r.score))
        .map(|r| r.first_move.clone())
        .collect();
    if &expected != answers || answers.contains(played) {
        return Some(false);
    }
    let mut budget = exchanges::Budget {
        remaining: exchanges::MAX_NODES,
        plies: exchanges::MAX_PLIES,
        deadline: deadline.into_std(),
    };
    for l in lines.iter().filter(|l| answers.contains(&l.first_move)) {
        if !evaluation::sound(board.turn(), best, l.score) {
            return Some(false);
        }
        let m = chess::parse_move(board, &l.first_move).ok()?;
        let local_gain = match exchanges::evaluate(board, m, &mut budget) {
            exchanges::Result::Settled { gain, .. } if gain > 0 => gain,
            exchanges::Result::Unresolved if m.is_capture() => return None,
            _ => return Some(false),
        };
        if l.variation.first() != Some(&l.first_move) || l.variation.len() < 3 {
            return None;
        }
        // The original proof needs two plies after the last recapture.
        let mut position = board.clone();
        let mut captures = 0;
        for movement in &l.variation {
            let next = chess::parse_move(&position, movement).ok()?;
            if !next.is_capture() || next.to() != m.to() {
                break;
            }
            position.play_unchecked(next);
            captures += 1;
        }
        if l.variation.len() < captures + 2 && !position.is_game_over() {
            return None;
        }
        let proof = crate::capture_publication::exchange::demonstration(
            board,
            &l.variation,
            m.to(),
            exchanges::balance(board, board.turn()),
        )
        .ok()?;
        if proof.is_none_or(|p| p.gain > local_gain) {
            return Some(false);
        }
    }
    (Instant::now() < deadline).then_some(true)
}

fn apply(db: &Connection, w: &Work, result: Option<bool>, now: i64) -> Result<()> {
    if crate::db::dataset(db)? != w.dataset
        || crate::capture_publication::eligibility::material_excluded(db, &w.game)?
    {
        return Ok(());
    }
    let current: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_puzzle_collection c JOIN game_puzzle_study s ON
 ((s.puzzle=?3 AND s.publication_version=?4) OR (s.alias_puzzle=?3 AND s.alias_version=?4))
 LEFT JOIN exchange_check x ON x.card=s.card
 WHERE c.game=?1 AND c.ply=?2 AND c.puzzle=?3 AND c.version=?4 AND s.card=?5 AND c.verified_motif=?6
 AND s.publication_current=1 AND s.withdrawn=0 AND x.status IS ?7)",
        params![
            w.game,
            w.ply,
            w.puzzle,
            w.version,
            w.card,
            chess::PuzzleTheme::WinningExchange.label(),
            w.previous
        ],
        |r| r.get(0),
    )?;
    if !current {
        return Ok(());
    }
    let disputed = w.previous.as_deref() == Some("disputed");
    let (status, retry) = match result {
        Some(true) => ("verified", 0),
        Some(false) if disputed => ("rejected", 0),
        Some(false) => ("disputed", now + 60),
        None => (if disputed { "disputed" } else { "pending" }, now + 900),
    };
    if matches!(w.previous.as_deref(), Some("disputed" | "pending")) && result != Some(true) {
        db.execute(
            "UPDATE exchange_check SET status=?,retry=?,game=?,ply=?,puzzle=?,version=? WHERE card=?",
            (status, retry, &w.game, w.ply, &w.puzzle, &w.version, &w.card),
        )?;
    } else {
        db.execute("DELETE FROM exchange_check WHERE card=?", [&w.card])?;
        db.execute(
            "INSERT INTO exchange_check SELECT ?1,?2,?3,?4,?5,?6,?7,puzzle,publication_version,alias_puzzle,alias_version
             FROM game_puzzle_study WHERE card=?1",
            params![w.card, w.puzzle, w.version, w.game, w.ply, status, retry],
        )?;
    }
    Ok(())
}

pub(crate) async fn step(path: &Path, writer: &Writer) -> Result<bool> {
    let deadline = Instant::now() + Duration::from_millis(wire::CONFIRM_MILLIS.into());
    let file = path.to_owned();
    let offer = optional_read::read_value(Reader::ImpactDispatch, path.to_owned(), move |db, _| {
        let tx = db.transaction()?;
        let Some(w) = pick(&tx, Utc::now().timestamp())? else {
            return Ok(None);
        };
        let position = hydrate(&tx, &w).ok();
        drop(tx);
        Ok(Some((
            w,
            position,
            wire::private_directory_owner(&file).ok(),
        )))
    })
    .await?;
    let Some((w, position, owner)) = offer else {
        return Ok(false);
    };
    let depth = if w.previous.as_deref() == Some("disputed") {
        18
    } else {
        16
    };
    let result = if let (Some(p), Some(owner)) = (position, owner) {
        match opening_engine::exchange_roots(
            path,
            owner,
            chess::fen(&p.board),
            p.history,
            depth,
            deadline,
        )
        .await
        {
            wire::SparRootsReply::Evaluated {
                engine,
                depth: actual,
                lines,
            } if actual == depth && !engine.trim().is_empty() && Instant::now() < deadline => {
                qualify(&p.board, &p.played, &p.answers, lines, deadline)
            }
            _ => None,
        }
    } else {
        None
    };
    writer
        .optional_transaction(
            (Instant::now() + Duration::from_millis(250)).into_std(),
            move |tx| apply(tx, &w, result, Utc::now().timestamp()),
        )
        .await?;
    Ok(true)
}

#[cfg(test)]
#[test]
fn complete_search_requires_payoff_and_exact_answers() -> Result<()> {
    let board = chess::position("7k/8/8/8/8/8/q7/R6K w - - 0 1")?;
    let lines = || {
        chess::legal(&board)
            .into_iter()
            .map(|m| wire::ReplyLine {
                score: wire::Score::Centipawns {
                    white: if m == "a1a2" { 500 } else { -500 },
                },
                variation: vec![m.clone(), "h8g8".into(), "h1g1".into()],
                first_move: m,
            })
            .collect::<Vec<_>>()
    };
    let answers = BTreeSet::from(["a1a2".to_owned()]);
    let check = |lines| {
        qualify(
            &board,
            "h1g1",
            &answers,
            lines,
            Instant::now() + Duration::from_secs(2),
        )
    };
    assert_eq!(check(lines()), Some(true));
    assert_eq!(check(vec![]), None);
    let mut short = lines();
    for line in &mut short {
        line.variation.truncate(2);
    }
    assert_eq!(check(short), None);
    let mut tied = lines();
    tied.iter_mut()
        .find(|l| l.first_move != "a1a2")
        .unwrap()
        .score = wire::Score::Centipawns { white: 480 };
    assert_eq!(check(tied), Some(false));
    let mut losing = lines();
    losing
        .iter_mut()
        .find(|l| l.first_move == "a1a2")
        .unwrap()
        .score = wire::Score::Centipawns { white: -100 };
    assert_eq!(check(losing), Some(false));
    Ok(())
}

#[cfg(test)]
#[test]
fn holds_fence_daily_and_practice_without_changing_user_holds() -> Result<()> {
    use crate::{daily_store, game_puzzles, queue_store};
    let dir = tempfile::tempdir()?;
    let mut db = crate::Database::init(&dir.path().join("hold.db"))?;
    let now = Utc::now().timestamp();
    let day = crate::learning::day_at(now)?;
    let tx = db.transaction()?;
    games::test_puzzle_game(&tx, "sample", Some(&day))?;
    let fen = "7k/5Q2/6K1/8/8/8/8/8 w - - 0 1";
    let board = chess::position(fen)?;
    let proof =
        chess::mates::prove(&board, std::time::Instant::now() + Duration::from_secs(2))?.unwrap();
    game_puzzles::publish_mate(
        &tx,
        "sample",
        Some(day.parse()?),
        &crate::scanner::MateFinding {
            ply: 7,
            position: chess::position_id(&board),
            fen: fen.into(),
            played: "g6h6".into(),
            covered: false,
            proof,
        },
    )?;
    tx.execute(
        "UPDATE game_puzzle_collection SET verified_motif='Winning exchange',mate=0",
        [],
    )?;
    for game in ["shared", "third"] {
        games::test_puzzle_game(&tx, game, Some(&day))?;
        tx.execute("INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,motif,mate,first_piece,verified_motif)
         SELECT ?,ply,puzzle,version,played_day,motif,mate,first_piece,verified_motif FROM game_puzzle_collection WHERE game='sample'",[game])?;
    }
    game_puzzles::prepare_study(&tx, &daily_store::game_puzzle_start(&day)?, &day)?;
    tx.commit()?;
    while !queue_store::seed_batch(&mut db)? {}
    daily_store::prepare_test_day(&mut db, now)?;
    let w = pick(&db, now)?.unwrap();
    assert_eq!(daily_store::order::head(&db, &day)?.unwrap().card, w.card);
    let launch = || {
        serde_json::from_value::<game_puzzles::Start>(serde_json::json!({
            "dataset":w.dataset,"puzzle":w.puzzle,"revision":w.version,
            "request":"12345678-9012-3456-7890-123456789012","practice":true
        }))
        .unwrap()
    };
    let tx = db.transaction()?;
    apply(&tx, &w, Some(false), now)?;
    apply(&tx, &w, Some(true), now)?;
    tx.commit()?;
    assert!(pick(&db, now)?.is_none());
    assert!(game_puzzles::start(&mut db, launch()).is_err());
    daily_store::prepare_test_day(&mut db, now)?;
    assert!(daily_store::order::head(&db, &day)?.is_none());
    assert_eq!(w.game, "sample");
    for removed in ["third", "sample"] {
        let tx = db.transaction()?;
        game_puzzles::withdraw_material(&tx, removed, 7)?;
        tx.commit()?;
        assert!(game_puzzles::start(&mut db, launch()).is_err());
        daily_store::prepare_test_day(&mut db, now)?;
        assert!(daily_store::order::head(&db, &day)?.is_none());
    }
    let retry = pick(&db, now + 60)?.unwrap();
    assert_eq!(retry.game, "shared");
    assert_eq!(retry.previous.as_deref(), Some("disputed"));
    // Model a withdrawn alias as the prior evidence source. The surviving
    // publication must become the full source of the terminal decision.
    {
        let tx = db.transaction()?;
        tx.execute(
            "UPDATE exchange_check SET puzzle='withdrawn-alias',version='old' WHERE card=?",
            [&w.card],
        )?;
        apply(&tx, &retry, Some(false), now + 60)?;
        assert!(pick(&tx, now + 3600)?.is_none());
        tx.rollback()?;
    }
    // Release after the Due lane has published a generation without the
    // held review. Order and optional maintenance must wait for recapture.
    {
        let tx = db.transaction()?;
        tx.execute(
            "UPDATE prepared_queue SET due_at=? WHERE card_id=?",
            (now - 10, &w.card),
        )?;
        tx.execute("UPDATE daily_day SET due_head=23,due_coverage=(SELECT coverage FROM daily_clock) WHERE day=?",[&day])?;
        apply(&tx, &retry, Some(true), now + 60)?;
        assert!(
            tx.query_row(
                "SELECT due_head IS NULL AND due_coverage IS NULL FROM daily_day WHERE day=?",
                [&day],
                |r| r.get::<_, bool>(0)
            )?,
            "released review needs a new due capture"
        );
        assert!(matches!(
            daily_store::maintenance_order(&tx, now)?,
            daily_store::MaintenanceOrder::Preparing
        ));
        tx.rollback()?;
    }
    db.execute("INSERT INTO study_card_holds VALUES(?,NULL)", [&w.card])?;
    apply(&db, &retry, Some(true), now + 60)?;
    assert_eq!(
        db.query_row(
            "SELECT tactic_hold_until FROM prepared_queue WHERE card_id=?",
            [&w.card],
            |r| r.get::<_, String>(0)
        )?,
        "~"
    );
    db.execute("DELETE FROM study_card_holds WHERE card=?", [&w.card])?;
    daily_store::prepare_test_day(&mut db, now)?;
    assert_eq!(daily_store::order::head(&db, &day)?.unwrap().card, w.card);
    game_puzzles::start(&mut db, launch())?;
    Ok(())
}

#[cfg(test)]
#[test]
fn competing_cards_follow_daily_cutoff_and_pending_changes() -> Result<()> {
    let db = Connection::open_in_memory()?;
    let now = Utc::now().timestamp();
    let day = crate::daily_store::day_at(now)?;
    db.execute_batch("
        CREATE TABLE metadata(dataset TEXT PRIMARY KEY);
        INSERT INTO metadata VALUES('priority');
        CREATE TABLE game_puzzle_collection(game,ply,puzzle,version,verified_motif,played_day,PRIMARY KEY(game,ply));
        CREATE TABLE game_puzzle_study(puzzle PRIMARY KEY,card UNIQUE,publication_version,alias_puzzle,alias_version,publication_current,withdrawn);
        CREATE TABLE games(id PRIMARY KEY,learner_color,outcome);
        CREATE TABLE game_tactic_cutoff_exclusions(game_id PRIMARY KEY);
        CREATE TABLE retired_material_game(game_id PRIMARY KEY);
        CREATE TABLE daily_day(day PRIMARY KEY,cutoff);
        CREATE TABLE prepared_queue(card_id PRIMARY KEY,kind,active,due_at,tactic_source,game_played_day,game_recency_exempt,availability_version,tactic_hold_until);
        CREATE TABLE queue_pending(card_id PRIMARY KEY);
        CREATE TABLE study_card_holds(card PRIMARY KEY,until_day);")?;
    // Include the production projection with no access to Learning or attempts.
    db.execute_batch(include_str!("db/exchange.sql"))?;
    db.execute("INSERT INTO daily_day VALUES(?,?)", (&day, now - 10))?;
    for (card, due) in [
        ("due", Some(now - 11)),
        ("pending", Some(now + 100)),
        ("intro", None),
        ("future", Some(now - 5)),
    ] {
        db.execute(
            "INSERT INTO game_puzzle_collection VALUES(?1,1,?1,'v','Winning exchange',?2)",
            (card, &day),
        )?;
        db.execute(
            "INSERT INTO game_puzzle_study VALUES(?1,?1,'v',NULL,NULL,1,0)",
            [card],
        )?;
        db.execute("INSERT INTO games VALUES(?,'white','1-0')", [card])?;
        db.execute(
            "INSERT INTO prepared_queue VALUES(?,'tactic',1,?,'games',?,1,5,NULL)",
            (card, due, &day),
        )?;
    }
    let first = || pick(&db, now).map(|v| v.unwrap().card);
    db.execute("INSERT INTO queue_pending VALUES('pending')", [])?;
    assert_eq!(first()?, "pending");
    db.execute("DELETE FROM queue_pending", [])?;
    assert_eq!(first()?, "due");
    db.execute(
        "INSERT INTO study_card_holds VALUES('due','9999-12-31')",
        [],
    )?;
    assert_eq!(first()?, "intro");
    db.execute(
        "UPDATE prepared_queue SET game_played_day='2000-01-01' WHERE card_id='intro'",
        [],
    )?;
    assert_eq!(first()?, "future");
    db.execute("INSERT INTO retired_material_game VALUES('future')", [])?;
    assert_eq!(first()?, "pending");
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn stalled_lesson_leaves_verified_exchange_eligible() -> Result<()> {
    use crate::{daily_store, full_line::Branch, game_ir::Mainline, game_puzzles, queue_store};
    use std::os::unix::fs::DirBuilderExt;
    use tokio::{net::UnixListener, time::timeout};

    let _slot = optional_read::optional_read_fixture().await?;
    let dir = tempfile::tempdir_in("/tmp")?;
    let path = dir.path().join("db");
    let mut db = crate::Database::init(&path)?;
    let now = Utc::now().timestamp();
    let day = daily_store::day_at(now)?;
    let fen = "7k/8/8/8/8/8/q7/R6K w - - 0 1";
    let game = Mainline::validate(&chess::Route {
        fen: fen.into(),
        moves: vec!["h1g1".into()],
    })?;
    let tx = db.transaction()?;
    games::test_puzzle_game(&tx, "exchange", Some(&day))?;
    tx.execute("UPDATE games SET game_ir=? WHERE id='exchange'", [game.encode()])?;
    game_puzzles::publish(
        &tx,
        "exchange",
        0,
        Some(day.parse()?),
        chess::PuzzleTheme::WinningExchange,
        "h1g1",
        fen,
        vec![Branch {
            moves: vec!["a1a2".into()],
            endings: vec![],
            checkmate_finish: false,
        }],
        false,
    )?;
    game_puzzles::prepare_study(&tx, &daily_store::game_puzzle_start(&day)?, &day)?;
    tx.commit()?;
    while !queue_store::seed_batch(&mut db)? {}
    daily_store::prepare_test_day(&mut db, now)?;
    let card = pick(&db, now)?.unwrap().card;
    assert_eq!(daily_store::order::head(&db, &day)?.unwrap().card, card);

    std::fs::DirBuilder::new().mode(0o700).create(path.with_extension("tq"))?;
    let lessons = UnixListener::bind(wire::lesson_path(&path))?;
    let impact = UnixListener::bind(wire::impact_path(&path))?;
    let writer = Writer::start(crate::Database::init(&path)?, None)?;
    let lesson = opening_engine::lesson_lines(&path, fen.into());
    tokio::pin!(lesson);
    let verify = async {
        let (mut held, _) = lessons.accept().await?;
        let request = wire::read_test_engine_request(&mut held).await?;
        assert!(matches!(request.mode, wire::EngineMode::LessonLines { .. }));
        let respond = async {
            let (mut stream, _) = impact.accept().await?;
            let request = wire::read_test_engine_request(&mut stream).await?;
            assert_eq!(request.fen, fen);
            assert!(matches!(request.mode, wire::EngineMode::HistoryRoots { depth: 16, .. }));
            let lines = chess::legal(&chess::position(fen)?)
                .into_iter()
                .map(|m| wire::ReplyLine {
                    score: wire::Score::Centipawns {
                        white: if m == "a1a2" { 500 } else { -500 },
                    },
                    variation: vec![m.clone(), "h8g8".into(), "h1g1".into()],
                    first_move: m,
                })
                .collect();
            wire::send(&mut stream, &wire::SparRootsReply::Evaluated {
                engine: "fixture".into(), depth: 16, lines,
            }).await?;
            Ok::<_, anyhow::Error>(())
        };
        let (worked, ()) = tokio::try_join!(step(&path, &writer), respond)?;
        assert!(worked);
        Ok::<_, anyhow::Error>(held)
    };
    let held = tokio::select! {
        _ = &mut lesson => anyhow::bail!("lesson ended before exchange verification"),
        result = timeout(Duration::from_secs(3), verify) => result??,
    };
    assert!(db.query_row(
        "SELECT status='verified' AND retry=0 AND tactic_hold_until IS NULL
         FROM exchange_check JOIN prepared_queue ON card_id=card WHERE card=?",
        [&card], |r| r.get::<_, bool>(0),
    )?);
    assert_eq!(daily_store::order::head(&db, &day)?.unwrap().card, card);
    drop(held);
    assert!(lesson.await.is_none());
    writer.close();
    Ok(())
}
