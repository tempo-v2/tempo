//! Host worker cursor over normalized Catalog payloads. The cursor and evidence
//! commit together; none of the source publications depend on this projection.
use crate::{
    chess, move_glyphs,
    tactic_evidence::{Evidence, validated_roots},
    tactic_worker_protocol::{GlyphWork, ScoredPosition},
};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::{Chess, Color, Position, Role};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};

const NEXT_SWEEP_SECONDS: i64 = 3600;

fn cursor(db: &Connection) -> Result<(u8, i64, usize, i64)> {
    Ok(db.query_row(
        "SELECT source,row_cursor,ply,next_sweep FROM move_glyph_batch WHERE singleton=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?)
}

pub(crate) fn status(db: &Connection) -> Result<Value> {
    let (source, row, ply, next_sweep) = cursor(db)?;
    let mut stmt = db.prepare(
        "SELECT source,examined,calculated,skipped,unavailable FROM move_glyph_counts ORDER BY source",
    )?;
    let sources = stmt
        .query_map([], |row| {
            Ok(json!({
                "source": (["personal", "game", "repertoire", "full_line"][row.get::<_, usize>(0)?]),
                "examined": row.get::<_, i64>(1)?, "calculated": row.get::<_, i64>(2)?,
                "cached": row.get::<_, i64>(3)?, "retryable": row.get::<_, i64>(4)?
            }))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(json!({"source":source, "row":row, "ply":ply, "next_sweep":next_sweep, "sources":sources}))
}

pub(crate) fn offer(db: &Connection, now: i64) -> Result<Option<GlyphWork>> {
    let (source, row, ply, next_sweep) = cursor(db)?;
    if next_sweep > now {
        return Ok(None);
    }
    let mut work = GlyphWork {
        source,
        row,
        ply,
        fen: None,
        movement: None,
        cached_engine: None,
        defense_fen: None,
    };
    let item = if source < 3 {
        crate::catalog::published_analysis_move(db, source, row, ply)?
    } else {
        crate::full_line_store::published_analysis_move(db, row, ply)?
    };
    let Some(item) = item else {
        work.row = 0;
        return Ok(Some(work));
    };
    work.row = item.row;
    work.ply = item.index;
    if let Some((fen, movement)) = item.position
        && let Ok(board) = chess::position(&fen)
        && let Ok(played) = chess::parse_move(&board, &movement)
    {
        let fen = chess::fen(&board);
        work.cached_engine = cached_engine(db, &fen)?;
        let mover = board.turn();
        let before = material(&board, mover);
        let after = board.clone().play(played)?;
        if after.legal_moves().iter().any(|reply| chess::offers_capture(&board, played, *reply) &&
            after.clone().play(*reply).is_ok_and(|accepted| material(&accepted, mover) < before))
            && !db.query_row(
                "SELECT EXISTS(SELECT 1 FROM move_glyph_sacrifice WHERE fen=?1 AND rules=1 AND movement=?2 AND engine=?3)",
                (&fen, &movement, work.cached_engine.as_deref()), |r| r.get::<_, bool>(0),
            )?
        {
            work.defense_fen = Some(chess::fen(&after));
        }
        work.fen = Some(fen);
        work.movement = Some(movement);
    }
    Ok(Some(work))
}

fn cached_engine(db: &Connection, fen: &str) -> Result<Option<String>> {
    Ok(db.query_row(
        "SELECT engine FROM move_glyph_evidence WHERE fen=?1 AND rules=1 AND scores IS NOT NULL",
        [fen],
        |row| row.get(0),
    ).optional()?)
}

type Cursor = (u8, i64, usize, i64);

pub(crate) struct Prepared {
    basis: Cursor,
    frame: Option<(String, String, String)>,
    sacrifice: Option<(String, bool)>,
    refresh_pending: bool,
}

pub(crate) fn apply(
    db: &mut Connection,
    work: GlyphWork,
    prepared: Prepared,
    now: i64,
) -> Result<()> {
    let tx = db.transaction()?;
    if cursor(&tx)? != prepared.basis {
        return Ok(());
    }
    if let Some(fen) = &work.fen
        && cached_engine(&tx, fen)? != work.cached_engine
    {
        return Ok(());
    }
    let calculated = prepared.frame.is_some();
    let needs_defense = work.defense_fen.is_some() && prepared.sacrifice.is_none();
    if let (Some(fen), Some((engine, glyphs, scores))) = (&work.fen, prepared.frame) {
        tx.execute(
            "INSERT INTO move_glyph_evidence VALUES (?1,1,?2,?3,?4)
             ON CONFLICT (fen,rules) DO UPDATE SET engine=excluded.engine,
                glyphs=excluded.glyphs, scores=excluded.scores
             WHERE engine!=excluded.engine OR scores IS NULL",
            (fen, engine, glyphs, scores),
        )?;
    } else if prepared.refresh_pending {
        // Keep complete display evidence while making the next sweep obtain a
        // root frame before retrying defense on the current engine.
        tx.execute(
            "UPDATE move_glyph_evidence SET scores=NULL WHERE fen=?1 AND rules=1 AND engine=?2",
            (&work.fen, &work.cached_engine),
        )?;
    }
    if let (Some(fen), Some(movement), Some((engine, proved))) =
        (&work.fen, &work.movement, prepared.sacrifice)
    {
        tx.execute(
            "INSERT INTO move_glyph_sacrifice VALUES (?1,1,?2,?3,?4)
             ON CONFLICT (fen,rules,movement) DO UPDATE SET engine=excluded.engine,
                proved=excluded.proved WHERE engine!=excluded.engine",
            (fen, movement, engine, proved),
        )?;
    }
    let (source, row, ply, wait) = if work.row == 0 {
        if work.source < 3 {
            (work.source + 1, 0, 0, 0)
        } else {
            (0, 0, 0, now + NEXT_SWEEP_SECONDS)
        }
    } else if work.fen.is_some() {
        (work.source, work.row, work.ply + 1, 0)
    } else {
        (work.source, work.row + 1, 0, 0)
    };
    let cached = work.cached_engine.is_some() && !calculated && !prepared.refresh_pending;
    let unavailable = (work.fen.is_some() && !cached && !calculated) || needs_defense;
    tx.execute(
        "UPDATE move_glyph_batch SET source=?1,row_cursor=?2,ply=?3,next_sweep=?4 WHERE singleton=1",
        (source, row, ply, wait),
    )?;
    if work.fen.is_some() {
        tx.execute(
            "UPDATE move_glyph_counts SET examined=examined+1,calculated=calculated+?2,
             skipped=skipped+?3,unavailable=unavailable+?4 WHERE source=?1",
            (work.source, calculated, cached, unavailable),
        )?;
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn prepare(
    db: &Connection,
    work: &GlyphWork,
    frame: Option<Value>,
    defense: Option<ScoredPosition>,
    now: i64,
) -> Result<Option<Prepared>> {
    let basis = cursor(db)?;
    if offer(db, now)?.as_ref() != Some(work) {
        return Ok(None);
    }
    let mut prepared = Prepared {
        basis,
        frame: None,
        sacrifice: None,
        refresh_pending: false,
    };
    let Some(fen) = &work.fen else {
        return Ok(Some(prepared));
    };
    let board = chess::strict_position(fen)?;
    let defense = if let (Some(defense), Some(expected)) = (defense, &work.defense_fen) {
        ensure!(&defense.fen == expected, "Wrong sacrifice defense position");
        let position = chess::strict_position(expected)?;
        let evidence: Evidence = serde_json::from_value(defense.evidence.clone())?;
        validated_roots(
            &position,
            &chess::legal(&position),
            move_glyphs::DEPTH,
            &evidence,
        )?;
        Some((defense.evidence, evidence))
    } else {
        None
    };
    let defense_engine = defense
        .as_ref()
        .and_then(|(_, evidence)| evaluated_engine(evidence));
    let refresh = work
        .cached_engine
        .as_deref()
        .zip(defense_engine)
        .is_some_and(|(cached, defense)| cached != defense);
    let offered_root = frame.map(serde_json::from_value::<Evidence>).transpose()?;
    let root = if work.cached_engine.is_none() || refresh {
        let root = offered_root.filter(|root| !refresh || evaluated_engine(root) == defense_engine);
        prepared.refresh_pending = refresh && root.is_none();
        if let Some(evidence @ Evidence::Evaluated { engine, .. }) = &root {
            let glyphs = move_glyphs::classify(&board, evidence)?;
            prepared.frame = Some((
                engine.clone(),
                serde_json::to_string(&glyphs)?,
                serde_json::to_string(evidence)?,
            ));
        }
        root
    } else if defense.is_some() {
        let scores: String = db.query_row(
            "SELECT scores FROM move_glyph_evidence WHERE fen=?1 AND rules=1",
            [fen],
            |row| row.get(0),
        )?;
        Some(serde_json::from_str(&scores)?)
    } else {
        None
    };
    if let (Some(root), Some((line_data, defense)), Some(movement)) =
        (root, defense, &work.movement)
        && let Some(engine) = evaluated_engine(&root)
        && Some(engine) == evaluated_engine(&defense)
    {
        prepared.sacrifice = sound_sacrifice(&board, movement, &root, &defense, &line_data)?
            .map(|proof| (engine.to_owned(), proof));
    }
    Ok(Some(prepared))
}

fn evaluated_engine(evidence: &Evidence) -> Option<&str> {
    match evidence {
        Evidence::Evaluated { engine, .. } => Some(engine),
        Evidence::Terminal => None,
    }
}

fn material(board: &Chess, color: Color) -> i32 {
    [
        (Role::Pawn, 1),
        (Role::Knight, 3),
        (Role::Bishop, 3),
        (Role::Rook, 5),
        (Role::Queen, 9),
    ]
    .into_iter()
    .map(|(role, value)| {
        value
            * (board.board().by_piece(role.of(color)).count() as i32
                - board.board().by_piece(role.of(!color)).count() as i32)
    })
    .sum()
}

fn sound_sacrifice(
    board: &Chess,
    movement: &str,
    root: &Evidence,
    defense: &Evidence,
    line_data: &Value,
) -> Result<Option<bool>> {
    let lines = validated_roots(board, &chess::legal(board), move_glyphs::DEPTH, root)?;
    let Some(line) = lines.iter().find(|line| line.first_move == movement) else {
        return Ok(Some(false));
    };
    let mover = board.turn();
    if !move_glyphs::sound(mover, lines[0].score, line.score) {
        return Ok(Some(false));
    }
    let played = chess::parse_move(board, movement)?;
    let after = board.clone().play(played)?;
    let choices = validated_roots(&after, &chess::legal(&after), move_glyphs::DEPTH, defense)?;
    let Some(scored) = line_data.get("lines").and_then(Value::as_array) else {
        return Ok(None);
    };
    let mut unfinished = false;
    for (reply, scored_reply) in choices.iter().zip(scored) {
        if !move_glyphs::equivalent(choices[0].score, reply.score) {
            continue;
        }
        let capture = chess::parse_move(&after, &reply.first_move)?;
        if !chess::offers_capture(board, played, capture) {
            continue;
        }
        let accepted = after.clone().play(capture)?;
        if material(&accepted, mover) >= material(board, mover) {
            continue;
        }
        let variation = &scored_reply["variation"];
        let response = (variation.get(0).and_then(Value::as_str) == Some(&reply.first_move))
            .then(|| variation.get(1).and_then(Value::as_str))
            .flatten()
            .and_then(|movement| chess::parse_move(&accepted, movement).ok());
        let Some(response) = response else {
            unfinished |= !accepted.is_game_over();
            continue;
        };
        let continuation = accepted.play(response)?;
        if continuation.is_checkmate() || material(&continuation, mover) < material(board, mover) {
            return Ok(Some(true));
        }
    }
    Ok((!unfinished).then_some(false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;

    fn frame(board: &Chess, engine: &str, best: &str, variation: Option<&[&str]>) -> Value {
        let mut legal = chess::legal(board);
        legal.sort_by_key(|movement| movement != best);
        json!({
            "status": "evaluated",
            "engine": engine,
            "depth": move_glyphs::DEPTH,
            "lines": legal.iter().map(|movement| {
                let mut line = json!({
                    "first_move": movement,
                    "score": {"kind": "centipawns", "white": if movement == best && board.turn() == Color::White { 300 } else { 0 }},
                });
                if movement == best && let Some(variation) = variation {
                    line["variation"] = json!(variation);
                }
                line
            }).collect::<Vec<_>>(),
        })
    }

    #[test]
    fn sacrifice_requires_the_solution_to_offer_the_captured_piece() -> Result<()> {
        for (fen, movement, capture, response, expected) in [
            (
                "4k3/8/8/8/8/6p1/7R/2K5 w - - 0 1",
                "c1b1",
                "g3h2",
                "b1c1",
                false,
            ),
            (
                "r3k3/8/8/8/8/8/N7/R1K5 w - - 0 1",
                "a2b4",
                "a8a1",
                "c1d2",
                true,
            ),
            (
                "4k3/8/8/8/3p4/8/4P3/2K5 w - - 0 1",
                "e2e4",
                "d4e3",
                "c1b1",
                true,
            ),
        ] {
            let directory = tempfile::tempdir()?;
            let mut db = Database::init(&directory.path().join("db"))?;
            let board = chess::position(fen)?;
            let after = board.clone().play(chess::parse_move(&board, movement)?)?;
            let accepted = after.clone().play(chess::parse_move(&after, capture)?)?;
            assert!(chess::parse_move(&accepted, response).is_ok());
            db.execute(
                "INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured)
                 VALUES('retained','tactic','Puzzle Rush','white',?1,?2,?3,1)",
                (
                    fen,
                    chess::position_id(&board),
                    json!([movement]).to_string(),
                ),
            )?;
            let work = offer(&db, 1)?.unwrap();
            let defense = ScoredPosition {
                fen: chess::fen(&after),
                evidence: frame(&after, "test", capture, Some(&[capture, response])),
            };
            let prepared = prepare(
                &db,
                &work,
                Some(frame(&board, "test", movement, None)),
                Some(defense),
                1,
            )?
            .unwrap();
            apply(&mut db, work.clone(), prepared, 1)?;
            let view = serde_json::to_value(move_glyphs::read(
                &db,
                chess::MoveContext {
                    fen: fen.into(),
                    movement: movement.into(),
                    played: None,
                },
            )?)?;
            assert_eq!(
                view["move"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|id| id == "sacrifice"),
                expected,
                "sacrifice annotation for {movement} {capture} {response}",
            );
            assert_eq!(
                work.defense_fen.is_some(),
                expected,
                "defense offer for {movement}"
            );
        }
        Ok(())
    }

    #[test]
    fn partial_defense_and_engine_change_retry_with_one_coherent_root() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("db");
        let mut db = Database::init(&path)?;
        let fen = "4k3/8/8/8/8/2p5/R7/2K5 w - - 0 1";
        let movement = "a2b2";
        let capture = "c3b2";
        let board = chess::position(fen)?;
        let after = board.clone().play(chess::parse_move(&board, movement)?)?;
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured)
             VALUES('retained','tactic','Puzzle Rush','white',?1,?2,?3,1)",
            (
                fen,
                chess::position_id(&board),
                json!([movement]).to_string(),
            ),
        )?;
        let defense = |engine: &str, variation: Option<&[&str]>| ScoredPosition {
            fen: chess::fen(&after),
            evidence: frame(&after, engine, capture, variation),
        };
        let rewind = |db: &Connection| -> Result<()> {
            db.execute(
                "UPDATE move_glyph_batch SET row_cursor=0,ply=0 WHERE singleton=1",
                [],
            )?;
            Ok(())
        };
        let proof = |db: &Connection| -> Result<Option<(String, bool)>> {
            Ok(db.query_row(
                "SELECT engine,proved FROM move_glyph_sacrifice WHERE fen=?1 AND rules=1 AND movement=?2",
                (fen, movement), |row| Ok((row.get(0)?, row.get(1)?)),
            ).optional()?)
        };

        let work = offer(&db, 1)?.unwrap();
        assert_eq!(
            work.defense_fen.as_deref(),
            Some(chess::fen(&after).as_str())
        );
        let root = frame(&board, "older", movement, None);
        let prepared = prepare(
            &db,
            &work,
            Some(root),
            Some(defense("older", Some(&[capture]))),
            1,
        )?
        .unwrap();
        apply(&mut db, work, prepared, 1)?;
        assert_eq!(proof(&db)?, None);
        rewind(&db)?;

        let work = offer(&db, 2)?.unwrap();
        assert_eq!(work.cached_engine.as_deref(), Some("older"));
        let prepared = prepare(
            &db,
            &work,
            None,
            Some(defense("older", Some(&[capture, "a1a8"]))),
            2,
        )?
        .unwrap();
        apply(&mut db, work.clone(), prepared, 2)?;
        assert_eq!(proof(&db)?, None);
        rewind(&db)?;

        db.execute(
            "INSERT INTO move_glyph_sacrifice VALUES (?1,1,'a2a1','older',1)",
            [fen],
        )?;
        let newest = Some(defense("newer", Some(&[capture, "c1d1"])));
        let prepared = prepare(&db, &work, None, newest.clone(), 3)?.unwrap();
        apply(&mut db, work.clone(), prepared, 3)?;
        assert_eq!(proof(&db)?, None);
        assert_eq!(cached_engine(&db, fen)?, None);
        rewind(&db)?;

        let new_work = offer(&db, 4)?.unwrap();
        assert!(new_work.cached_engine.is_none());
        let newest_root = frame(&board, "newer", movement, None);
        let prepared = prepare(&db, &new_work, Some(newest_root), newest, 4)?.unwrap();
        // An old preparation racing this one cannot replace its display evidence.
        let replay = prepare(
            &db,
            &new_work,
            Some(frame(&board, "older", movement, None)),
            Some(defense("older", Some(&[capture, "c1d1"]))),
            4,
        )?
        .unwrap();
        apply(&mut db, new_work.clone(), prepared, 4)?;
        assert_eq!(cached_engine(&db, fen)?.as_deref(), Some("newer"));
        assert_eq!(proof(&db)?, Some(("newer".into(), true)));
        rewind(&db)?;
        let before = db.total_changes();
        apply(&mut db, new_work, replay, 4)?;
        assert_eq!(db.total_changes(), before);
        let read = move_glyphs::read(
            &db,
            chess::MoveContext {
                fen: fen.into(),
                movement: movement.into(),
                played: None,
            },
        )?;
        assert_eq!(serde_json::to_value(read)?["move"][0], "sacrifice");
        assert!(offer(&db, 5)?.unwrap().defense_fen.is_none());
        let stale = move_glyphs::read(
            &db,
            chess::MoveContext {
                fen: fen.into(),
                movement: "a2a1".into(),
                played: None,
            },
        )?;
        assert_eq!(serde_json::to_value(stale)?["move"], json!([]));
        Ok(())
    }

    #[test]
    fn schema_74_adds_glyphs_without_refencing_study_order() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("db");
        let mut predecessor = Database::predecessor(&path, 74)?;
        predecessor.execute(
            "UPDATE study_order_state SET revision=10,basis=10,captured_revision=10,
             authored_prefix_ready=1 WHERE singleton=1",
            [],
        )?;
        // Exercise the glyph DDL independently of later Study order fences.
        let tx = predecessor.transaction()?;
        tx.execute_batch(include_str!("move_glyphs.sql"))?;
        tx.commit()?;
        drop(predecessor);
        let db = Database::open(&path)?;
        let order = db.query_row(
            "SELECT revision,basis,captured_revision FROM study_order_state WHERE singleton=1",
            [],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            },
        )?;
        assert_eq!(order, (10, Some(10), Some(10)));
        assert_eq!(
            db.query_row("SELECT count(*) FROM move_glyph_evidence", [], |row| row
                .get::<_, i64>(0))?,
            0
        );
        Ok(())
    }

    #[test]
    fn schema_75_adds_glyphs_and_preserves_focused_study() -> Result<()> {
        use crate::{catalog, daily_store, daily_store::focus};

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("db");
        let mut predecessor = Database::predecessor(&path, 75)?;
        let now = chrono::Utc::now().timestamp();
        let dataset = crate::db::dataset(&predecessor)?;
        let day = daily_store::day_at(now)?;
        let repertoire = catalog::save_opening(
            &predecessor,
            &catalog::OpeningInput {
                name: "Retained focus".into(),
                color: "white".into(),
                route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 *")?.main,
                start_at: 0,
            },
            None,
        )?;
        let start = || focus::Command::Start {
            dataset: dataset.clone(),
            request: "00000000000000000000000000000001".into(),
            day: day.clone(),
            expected: 0,
            scope: focus::Scope {
                repertoire: repertoire.clone(),
                color: "white".into(),
                line: None,
            },
        };
        let receipt = serde_json::to_value(focus::apply(&mut predecessor, start(), now)?)?;
        assert_eq!(receipt["active"], true);
        while !crate::queue_store::seed_batch(&mut predecessor)? {}
        daily_store::prepare_test_day(&mut predecessor, now)?;
        let status = serde_json::to_value(focus::status(&predecessor, now)?)?;
        assert_eq!(status["focus"]["scope"]["repertoire"], repertoire);
        let ready_order = |db: &Connection| -> Result<(i64, i64, i64, i64)> {
            Ok(db.query_row(
                "SELECT revision,basis,captured_revision,head FROM study_order_state
                 WHERE singleton=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?)
        };
        let order = ready_order(&predecessor)?;
        assert_eq!(order.0, order.1);
        assert!(!predecessor.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='move_glyph_evidence')",
            [],
            |row| row.get::<_, bool>(0),
        )?);
        let tx = predecessor.transaction()?;
        tx.execute_batch(include_str!("move_glyphs.sql"))?;
        tx.commit()?;
        drop(predecessor);
        let mut db = Database::open(&path)?;
        assert_eq!(ready_order(&db)?, order);
        assert_eq!(serde_json::to_value(focus::status(&db, now)?)?, status);
        let writes = db.total_changes();
        assert_eq!(
            serde_json::to_value(focus::apply(&mut db, start(), now)?)?,
            receipt
        );
        assert_eq!(db.total_changes(), writes);
        assert_eq!(
            db.query_row("SELECT count(*) FROM move_glyph_evidence", [], |row| row
                .get::<_, i64>(0))?,
            0
        );
        Ok(())
    }

    #[test]
    fn schema_73_migrates_and_batch_checkout_replays_with_no_extra_writes() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("db");
        let predecessor = Database::predecessor(&path, 73)?;
        let dataset = crate::db::dataset(&predecessor)?;
        let fen = "7k/8/5KQ1/8/8/8/8/8 w - - 0 1";
        let board = chess::position(fen)?;
        predecessor.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured)
             VALUES('retained','tactic','Puzzle Rush','white',?1,?2,'[\"g6g7\"]',1)",
            (fen, chess::position_id(&board)),
        )?;
        drop(predecessor);
        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        assert_eq!(crate::db::dataset(&db)?, dataset);
        let work = offer(&db, 1)?.expect("retained position");
        assert_eq!(work.movement.as_deref(), Some("g6g7"));
        let mut legal = chess::legal(&board);
        legal.sort_by_key(|movement| movement != "g6g7");
        let frame = json!({
            "status":"evaluated", "engine":"fixture", "depth":10,
            "lines":legal.iter().map(|movement| json!({
                "first_move":movement,
                "score":if movement=="g6g7" { json!({"kind":"mate","winner":"white","moves":1}) }
                    else { json!({"kind":"centipawns","white":0}) },
            })).collect::<Vec<_>>(),
        });
        let first = prepare(&db, &work, Some(frame.clone()), None, 1)?.unwrap();
        let replay = prepare(&db, &work, Some(frame), None, 1)?.unwrap();
        apply(&mut db, work.clone(), first, 1)?;
        let before = db.total_changes();
        apply(&mut db, work.clone(), replay, 1)?;
        assert_eq!(db.total_changes(), before);
        let read = move_glyphs::read(
            &db,
            chess::MoveContext {
                fen: fen.into(),
                movement: "g6g7".into(),
                played: None,
            },
        )?;
        assert_eq!(
            serde_json::to_value(read)?["move"],
            json!(["only_move", "white_winning"])
        );
        assert!(prepare(&db, &work, None, None, 1)?.is_none());
        Ok(())
    }
}
