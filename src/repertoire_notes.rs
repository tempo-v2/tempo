//! Explicit transfer for one published repertoire. Only mistake notes and the
//! import receipt are writable. Routes are read once per export, never on import.
#[cfg(test)]
mod tests;

use crate::{
    chess, db,
    mistake_notes::{self, MistakeNote, saved_mistake, store_mistake},
    opening_catalog::daily_reads,
    study_disclosure,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

const MAX_LINES: usize = 512;
const MAX_PLIES: usize = 4096;
const MAX_NOTES: usize = 128;
const MAX_BYTES: usize = 1024 * 1024;

#[derive(Debug)]
pub struct Rejected(&'static str);

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Rejected {}

#[derive(Deserialize, Serialize)]
pub struct Scope {
    dataset: String,
    repertoire: String,
    color: String,
}

#[derive(Deserialize, Serialize)]
pub struct Import {
    #[serde(flatten)]
    scope: Scope,
    request: String,
    notes: Vec<Change>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Change {
    fen: String,
    movement: String,
    expected: i64,
    note: MistakeNote,
}

impl Scope {
    fn validate(&self, db: &Connection) -> Result<()> {
        ensure!(
            self.dataset == db::dataset(db)?
                && (1..=128).contains(&self.repertoire.len())
                && matches!(self.color.as_str(), "white" | "black"),
            Rejected("Invalid repertoire or profile")
        );
        Ok(())
    }

    fn eligible(&self, db: &Connection, position: &str, movement: &str) -> Result<bool> {
        mistake_notes::eligible(db, &self.repertoire, &self.color, position, movement)
    }
}

pub fn export(db: &mut Connection, scope: Scope) -> Result<Value> {
    let tx = db.unchecked_transaction()?;
    scope.validate(&tx)?;
    let withheld = study_disclosure::withheld_opening_positions(&tx)?;
    let mut positions = HashMap::new();
    let mut lines = Vec::new();
    let mut after = String::new();
    let mut remaining = MAX_BYTES;
    let mut plies = 0;
    loop {
        let page = daily_reads::routes_after(
            &tx,
            &scope.repertoire,
            &scope.color,
            &after,
            None,
            remaining,
        )?;
        if page.is_empty() {
            break;
        }
        ensure!(
            lines.len() + page.len() <= MAX_LINES,
            "Too many lines to export"
        );
        for row in page {
            after = row.line;
            let raw = row
                .route
                .context("Repertoire route unavailable or too large")?;
            remaining = remaining
                .checked_sub(raw.len())
                .context("Repertoire too large")?;
            let route: chess::Route = serde_json::from_str(&raw)?;
            plies += route.moves.len();
            ensure!(plies <= MAX_PLIES, "Too many moves to export");
            chess::visit_route(&route, |_, board, _| {
                let position = chess::position_id(board);
                if withheld.contains(&position) {
                    return Err(study_disclosure::OpeningAnswerWithheld.into());
                }
                positions
                    .entry(position)
                    .or_insert_with(|| chess::fen(board));
                Ok(())
            })?;
            lines.push(route);
        }
    }
    ensure!(!lines.is_empty(), "Repertoire unavailable");
    let mut notes = Vec::new();
    let mut omitted = 0;
    let mut active = 0;
    let mut stmt = tx.prepare(
        "SELECT position,movement,revision,CASE WHEN octet_length(note)<=?3 THEN note END
         FROM mistake_notes WHERE repertoire=?1 AND color=?2
         ORDER BY position,movement LIMIT ?4",
    )?;
    let mut rows = stmt.query((&scope.repertoire, &scope.color, 32768, MAX_LINES + 1))?;
    let mut examined = 0;
    while let Some(row) = rows.next()? {
        examined += 1;
        ensure!(
            examined <= MAX_LINES,
            "Too many saved note revisions to export"
        );
        let position: String = row.get(0)?;
        let movement: String = row.get(1)?;
        let revision: i64 = row.get(2)?;
        let raw: String = row.get(3)?;
        let note: MistakeNote = serde_json::from_str(&raw)?;
        note.validate()?;
        let live = !note.text.is_empty() || !note.shapes.is_empty();
        let Some(fen) = positions.get(&position) else {
            omitted += usize::from(live);
            continue;
        };
        if !scope.eligible(&tx, &position, &movement)? {
            omitted += usize::from(live);
            continue;
        }
        active += usize::from(live);
        ensure!(active <= MAX_NOTES, "Too many notes to export");
        notes.push(json!({"fen":fen,"movement":movement,"revision":revision,"note":note}));
    }
    let result = json!({"lines":lines,"notes":notes,"omitted":omitted});
    ensure!(
        serde_json::to_vec(&result)?.len() <= MAX_BYTES,
        "Repertoire too large"
    );
    Ok(result)
}

pub fn import(db: &mut Connection, input: Import) -> Result<Value> {
    ensure!(
        input.request.len() == 32
            && input.request.bytes().all(|b| b.is_ascii_hexdigit())
            && (1..=MAX_NOTES).contains(&input.notes.len()),
        Rejected("Invalid import request")
    );
    let command = serde_json::to_string(&input)?;
    ensure!(command.len() <= MAX_BYTES, Rejected("Import too large"));
    let digest = chess::id(&["mistake-notes-import-v1", &command]);
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    input.scope.validate(&tx)?;
    let result = json!({"request":input.request,"saved":input.notes.len()});
    let previous: Option<String> = tx
        .query_row(
            "SELECT command FROM mistake_import_receipts WHERE request=?1",
            [&input.request],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(previous) = previous {
        ensure!(previous == digest, Rejected("Import request already used"));
        return Ok(result);
    }
    let withheld = study_disclosure::withheld_opening_positions(&tx)?;
    let mut seen = HashSet::new();
    for change in &input.notes {
        change
            .note
            .validate()
            .map_err(|_| Rejected("Invalid mistake note"))?;
        ensure!(
            (1..=128).contains(&change.fen.len())
                && change.movement.len() <= 5
                && (0..i64::MAX).contains(&change.expected)
                && (!change.note.text.is_empty() || !change.note.shapes.is_empty()),
            Rejected("Invalid mistake note")
        );
        let board = chess::position(&change.fen).map_err(|_| Rejected("Invalid position"))?;
        let position = chess::position_id(&board);
        ensure!(
            chess::uci(
                chess::parse_move(&board, &change.movement)
                    .map_err(|_| Rejected("Invalid move"))?
            ) == change.movement
                && seen.insert((position.clone(), &change.movement)),
            Rejected("Duplicate or invalid mistake")
        );
        study_disclosure::check_opening_positions(std::slice::from_ref(&position), &withheld)
            .map_err(|_| {
                Rejected("Finish the active Study exercise before importing these notes.")
            })?;
        ensure!(
            input.scope.eligible(&tx, &position, &change.movement)?,
            Rejected("Mistake does not match this repertoire")
        );
        let key = [
            input.scope.repertoire.clone(),
            input.scope.color.clone(),
            position,
            change.movement.clone(),
        ];

        ensure!(
            saved_mistake(&tx, &key)?.0 == change.expected,
            Rejected("Note changed. Preview the import again.")
        );
        store_mistake(&tx, &key, change.expected, &change.note)?;
    }
    tx.execute(
        "INSERT INTO mistake_import_receipts(request,command) VALUES(?1,?2)",
        (&input.request, digest),
    )?;
    tx.commit()?;
    Ok(result)
}
