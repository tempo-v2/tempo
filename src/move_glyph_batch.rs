//! Host worker cursor over normalized Catalog payloads. The cursor and evidence
//! commit together; none of the source publications depend on this projection.
use crate::{
    chess, move_glyphs,
    tactic_evidence::{Evidence, validated_roots},
    tactic_worker_protocol::{GlyphWork, ScoredPosition},
};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::{Chess, Color, Position, Role};
use rusqlite::Connection;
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
        cached: false,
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
        work.cached = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM move_glyph_evidence WHERE fen=?1 AND rules=1)",
            [&fen],
            |r| r.get(0),
        )?;
        let mover = board.turn();
        let before = material(&board, mover);
        let after = board.play(played)?;
        if after.legal_moves().iter().any(|reply| reply.is_capture() &&
            after.clone().play(*reply).is_ok_and(|accepted| material(&accepted, mover) < before))
            && !db.query_row(
                "SELECT EXISTS(SELECT 1 FROM move_glyph_sacrifice WHERE fen=?1 AND rules=1 AND movement=?2)",
                (&fen, &movement), |r| r.get::<_, bool>(0),
            )?
        {
            work.defense_fen = Some(chess::fen(&after));
        }
        work.fen = Some(fen);
        work.movement = Some(movement);
    }
    Ok(Some(work))
}

type Cursor = (u8, i64, usize, i64);

pub(crate) struct Prepared {
    basis: Cursor,
    frame: Option<(String, String, String)>,
    sacrifice: Option<bool>,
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
    let calculated = prepared.frame.is_some();
    if let (Some(fen), Some((engine, glyphs, scores))) = (&work.fen, prepared.frame) {
        tx.execute(
            "INSERT INTO move_glyph_evidence VALUES (?1,1,?2,?3,?4) ON CONFLICT DO NOTHING",
            (fen, engine, glyphs, scores),
        )?;
    }
    if let (Some(fen), Some(movement), Some(proved)) =
        (&work.fen, &work.movement, prepared.sacrifice)
    {
        tx.execute(
            "INSERT INTO move_glyph_sacrifice VALUES (?1,1,?2,?3) ON CONFLICT DO NOTHING",
            (fen, movement, proved),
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
    let unavailable = (work.fen.is_some() && !work.cached && !calculated)
        || (work.defense_fen.is_some() && prepared.sacrifice.is_none());
    tx.execute(
        "UPDATE move_glyph_batch SET source=?1,row_cursor=?2,ply=?3,next_sweep=?4 WHERE singleton=1",
        (source, row, ply, wait),
    )?;
    if work.fen.is_some() {
        tx.execute(
            "UPDATE move_glyph_counts SET examined=examined+1,calculated=calculated+?2,
             skipped=skipped+?3,unavailable=unavailable+?4 WHERE source=?1",
            (work.source, calculated, work.cached, unavailable),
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
    };
    let Some(fen) = &work.fen else {
        return Ok(Some(prepared));
    };
    let board = chess::strict_position(fen)?;
    let root: Option<Evidence> = if work.cached && defense.is_some() {
        db.query_row(
            "SELECT scores FROM move_glyph_evidence WHERE fen=?1 AND rules=1",
            [fen],
            |row| row.get::<_, Option<String>>(0),
        )?
        .map(|scores| serde_json::from_str(&scores))
        .transpose()?
    } else if !work.cached {
        frame.map(serde_json::from_value).transpose()?
    } else {
        None
    };
    if let Some(evidence @ Evidence::Evaluated { engine, .. }) = &root {
        if !work.cached {
            let glyphs = move_glyphs::classify(&board, evidence)?;
            prepared.frame = Some((
                engine.clone(),
                serde_json::to_string(&glyphs)?,
                serde_json::to_string(evidence)?,
            ));
        }
        if let (Some(movement), Some(defense), Some(expected)) =
            (&work.movement, defense, &work.defense_fen)
        {
            ensure!(&defense.fen == expected, "Wrong sacrifice defense position");
            prepared.sacrifice = sound_sacrifice(&board, movement, evidence, defense)?;
        }
    }
    Ok(Some(prepared))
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
    defense: ScoredPosition,
) -> Result<Option<bool>> {
    let lines = validated_roots(board, &chess::legal(board), move_glyphs::DEPTH, root)?;
    let Some(line) = lines.iter().find(|line| line.first_move == movement) else {
        return Ok(Some(false));
    };
    let mover = board.turn();
    if !move_glyphs::sound(mover, lines[0].score, line.score) {
        return Ok(Some(false));
    }
    let after = board.clone().play(chess::parse_move(board, movement)?)?;
    ensure!(
        chess::fen(&after) == defense.fen,
        "Wrong sacrifice defense position"
    );
    let evidence: Evidence = serde_json::from_value(defense.evidence.clone())?;
    if !matches!((root, &evidence),
        (Evidence::Evaluated { engine: root_engine, .. }, Evidence::Evaluated { engine, .. }) if root_engine == engine)
    {
        return Ok(None);
    }
    let choices = validated_roots(&after, &chess::legal(&after), move_glyphs::DEPTH, &evidence)?;
    let Some(scored) = defense.evidence.get("lines").and_then(Value::as_array) else {
        return Ok(Some(false));
    };
    for (reply, scored_reply) in choices.iter().zip(scored) {
        if !move_glyphs::equivalent(choices[0].score, reply.score) {
            continue;
        }
        let capture = chess::parse_move(&after, &reply.first_move)?;
        if !capture.is_capture() {
            continue;
        }
        let accepted = after.clone().play(capture)?;
        if material(&accepted, mover) >= material(board, mover) {
            continue;
        }
        let Some(response) = scored_reply["variation"].get(1).and_then(Value::as_str) else {
            continue;
        };
        if let Ok(response) = chess::parse_move(&accepted, response) {
            let continuation = accepted.play(response)?;
            if continuation.is_checkmate()
                || material(&continuation, mover) < material(board, mover)
            {
                return Ok(Some(true));
            }
        }
    }
    Ok(Some(false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;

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
