//! Private annotations for one wrong move in a published opening.
//! Study discloses accepted misses. Browse checks the current public answer.
//! Only the note owner reads or writes annotation rows and save receipts.
use crate::{
    catalog, chess, db,
    opening_line::{self, StepQuery},
    study_disclosure,
};
use anyhow::{Context, Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Deserialize, Serialize, PartialEq, Default, Clone)]
pub struct MistakeNote {
    pub(crate) text: String,
    pub(crate) shapes: Vec<(String, Option<String>)>,
}

impl MistakeNote {
    pub(crate) fn validate(&self) -> Result<()> {
        let square = |s: &String| matches!(s.as_bytes(), [b'a'..=b'h', b'1'..=b'8']);
        ensure!(
            self.text.len() <= 4096
                && self.shapes.len() <= 32
                && self
                    .shapes
                    .iter()
                    .all(|(a, b)| square(a) && b.as_ref().is_none_or(square)),
            "Invalid mistake note"
        );
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SaveMistake {
    request: String,
    step: Option<StepQuery>,
    browse: Option<BrowseMistake>,
    expected: i64,
    note: MistakeNote,
}

pub(crate) fn saved_mistake(db: &Connection, key: &[String; 4]) -> Result<(i64, MistakeNote)> {
    let row: Option<(i64,String)> = db.query_row(
        "SELECT revision,note FROM mistake_notes WHERE repertoire=?1 AND color=?2 AND position=?3 AND movement=?4",
        (&key[0], &key[1], &key[2], &key[3]), |r| Ok((r.get(0)?,r.get(1)?))).optional()?;
    match row {
        Some((rev, note)) => Ok((rev, serde_json::from_str(&note)?)),
        None => Ok((0, MistakeNote::default())),
    }
}

pub(crate) fn eligible(
    db: &Connection,
    repertoire: &str,
    color: &str,
    position: &str,
    movement: &str,
) -> Result<bool> {
    Ok(
        catalog::coverage_reply_move(db, repertoire, color, position)?
            .is_some_and(|reply| reply != movement),
    )
}

fn study_address(db: &Connection, step: &StepQuery) -> Result<Option<([String; 4], String)>> {
    let Some((key, fen)) = opening_line::mistake_address(db, step)? else {
        return Ok(None);
    };
    Ok(eligible(db, &key[0], &key[1], &key[2], &key[3])?.then_some((key, fen)))
}

pub fn mistake(db: &mut Connection, step: StepQuery) -> Result<Value> {
    let tx = db.transaction()?;
    let Some((key, fen)) = study_address(&tx, &step)? else {
        return Ok(Value::Null);
    };
    let (revision, note) = saved_mistake(&tx, &key)?;
    Ok(serde_json::json!({"movement":key[3],"fen":fen,"revision":revision,"note":note}))
}

pub(crate) fn store_mistake(
    db: &Connection,
    key: &[String; 4],
    expected: i64,
    note: &MistakeNote,
) -> Result<()> {
    note.validate()?;
    let revision = expected.checked_add(1).context("Invalid note revision")?;
    let changed = db.execute(
        "INSERT INTO mistake_notes(repertoire,color,position,movement,revision,note)
         SELECT ?1,?2,?3,?4,?5,?6 WHERE ?7=0 OR EXISTS(
            SELECT 1 FROM mistake_notes WHERE (repertoire,color,position,movement,revision)=(?1,?2,?3,?4,?7))
         ON CONFLICT(repertoire,color,position,movement) DO UPDATE SET revision=excluded.revision,note=excluded.note
         WHERE mistake_notes.revision=?7",
        (&key[0],&key[1],&key[2],&key[3],revision,serde_json::to_string(note)?,expected),
    )?;
    ensure!(changed == 1, "Note changed. Reload before editing.");
    Ok(())
}

pub fn save_mistake(db: &mut Connection, input: SaveMistake) -> Result<Value> {
    ensure!(
        input.request.len() == 32
            && input.request.bytes().all(|b| b.is_ascii_hexdigit())
            && input.expected >= 0,
        "Invalid mistake request"
    );
    input.note.validate()?;
    let dataset = match (&input.step, &input.browse) {
        (Some(step), None) => &step.dataset,
        (None, Some(browse)) => &browse.dataset,
        _ => anyhow::bail!("Choose one mistake"),
    };
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    db::check_dataset(&tx, dataset)?;
    let command = serde_json::to_string(&input)?;
    let receipt: Option<(String, i64)> = tx
        .query_row(
            "SELECT command,revision FROM mistake_note_receipts WHERE request=?1",
            [&input.request],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((saved, revision)) = receipt {
        ensure!(saved == command, "Mistake request already used");
        return Ok(json!({"request":input.request,"revision":revision}));
    }
    let key = match (&input.step, &input.browse) {
        (Some(step), None) => study_address(&tx, step)?.map(|(key, _)| key),
        (None, Some(browse)) => browse_address(&tx, browse)?,
        _ => unreachable!(),
    };
    let Some(key) = key else {
        return Ok(json!({"request":input.request,"status":"unavailable"}));
    };
    let (current, note) = saved_mistake(&tx, &key)?;
    if current != input.expected {
        return Ok(
            json!({"request":input.request,"status":"conflict","revision":current,"note":note}),
        );
    }
    store_mistake(&tx, &key, current, &input.note)?;
    let revision = current + 1;
    tx.execute(
        "INSERT INTO mistake_note_receipts(request,command,revision) VALUES(?1,?2,?3)",
        (&input.request, command, revision),
    )?;
    tx.commit()?;
    Ok(json!({"request":input.request,"revision":revision}))
}

#[derive(Deserialize, Serialize)]
pub struct BrowseMistake {
    dataset: String,
    repertoire: String,
    color: String,
    fen: String,
    movement: String,
}

fn browse_address(db: &Connection, input: &BrowseMistake) -> Result<Option<[String; 4]>> {
    ensure!(
        input.dataset == db::dataset(db)?
            && input.color.len() <= 5
            && input.fen.len() <= 128
            && input.repertoire.len() <= 128
            && input.movement.len() <= 5,
        "Invalid address"
    );
    let board = chess::position(&input.fen)?;
    let position = chess::position_id(&board);
    if study_disclosure::withheld_opening_positions(db)?.contains(&position)
        || chess::color_name(board.turn()) != input.color
    {
        return Ok(None);
    }
    let movement = chess::uci(chess::parse_move(&board, &input.movement)?);
    if !eligible(db, &input.repertoire, &input.color, &position, &movement)? {
        return Ok(None);
    }
    Ok(Some([
        input.repertoire.clone(),
        input.color.clone(),
        position,
        movement,
    ]))
}

pub fn browse_mistake(db: &mut Connection, input: BrowseMistake) -> Result<Value> {
    let tx = db.transaction()?;
    let Some(key) = browse_address(&tx, &input)? else {
        return Ok(Value::Null);
    };
    let (revision, note) = saved_mistake(&tx, &key)?;
    Ok(serde_json::json!({"movement":key[3],"fen":input.fen,"revision":revision,"note":note}))
}
