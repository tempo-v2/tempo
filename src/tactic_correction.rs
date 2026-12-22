//! Ungraded practice of the remaining issued tactic solution.
use crate::{chess, study::Conflict};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
pub struct Playback {
    pub before: String,
    pub moves: Vec<String>,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct View {
    pub step: usize,
    pub fen: String,
    pub guide: Option<String>,
    pub last_move: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playback: Option<Playback>,
}

#[derive(Deserialize)]
pub struct Command {
    pub dataset: String,
    pub activity: i64,
    pub step: usize,
    pub played: String,
}

pub fn start(
    db: &Connection,
    kind: &str,
    id: i64,
    fen: &str,
    moves: &[String],
    first_play: bool,
) -> Result<()> {
    ensure!(
        !moves.is_empty() && moves.len() <= chess::MAX_PLIES,
        Conflict::Attempt
    );
    db.execute("INSERT INTO tactic_correction(kind,activity,fen,moves,total,first_play) VALUES(?1,?2,?3,?4,?5,?6)",
        (kind,id,fen,serde_json::to_string(moves)?,moves.len(),first_play))?;
    Ok(())
}

fn load(db: &Connection, kind: &str, id: i64) -> Result<Option<(chess::Route, usize)>> {
    let row = db
        .query_row(
            "SELECT fen,moves,step FROM tactic_correction WHERE kind=?1 AND activity=?2",
            (kind, id),
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, usize>(2)?,
                ))
            },
        )
        .optional()?;
    row.map(|(fen, moves, step)| {
        Ok((
            chess::Route {
                fen,
                moves: serde_json::from_str(&moves)?,
            },
            step,
        ))
    })
    .transpose()
}

fn project(route: &chess::Route, step: usize) -> Result<View> {
    Ok(View {
        step,
        fen: chess::fen(&chess::board_at(route, step)?),
        guide: route.moves.get(step).cloned(),
        last_move: step
            .checked_sub(1)
            .and_then(|p| route.moves.get(p).cloned()),
        playback: None,
    })
}

pub fn view(db: &Connection, kind: &str, id: i64, initial: bool) -> Result<Option<View>> {
    if initial && !db.query_row("SELECT EXISTS(SELECT 1 FROM tactic_correction WHERE kind=?1 AND activity=?2 AND receipt_visible=1)",
        (kind,id), |r| r.get::<_,bool>(0))? {
        return Ok(None);
    }
    load(db, kind, id)?
        .map(|(route, step)| project(&route, if initial { 0 } else { step }))
        .transpose()
}

pub fn pending(db: &Connection, kind: &str, id: i64) -> Result<bool> {
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM tactic_correction WHERE kind=?1 AND activity=?2 AND step<total)",
       (kind,id), |r| r.get(0))?)
}

pub fn pending_first(db: &Connection, after: i64) -> Result<Vec<i64>> {
    let mut statement = db.prepare(
        "SELECT activity FROM tactic_correction WHERE kind='puzzle' AND first_play=1
         AND step<total AND activity>?1 ORDER BY activity LIMIT 50",
    )?;
    Ok(statement
        .query_map([after], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

pub fn retain_legacy_answer(
    db: &Connection,
    attempt: i64,
    fen: &str,
    moves: &[String],
) -> Result<()> {
    start(db, "answer", attempt, fen, moves, false)?;
    db.execute(
        "UPDATE tactic_correction SET receipt_visible=0 WHERE kind='answer' AND activity=?1",
        [attempt],
    )?;
    Ok(())
}

pub fn replay(tx: &Transaction<'_>, kind: &str, input: &Command) -> Result<Option<View>> {
    let saved = tx.query_row("SELECT played,reply FROM tactic_correction_receipt WHERE kind=?1 AND activity=?2 AND step=?3",
        (kind,input.activity,input.step), |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).optional()?;
    saved
        .map(|(played, reply)| {
            ensure!(played == input.played, Conflict::Submission);
            Ok(serde_json::from_str(&reply)?)
        })
        .transpose()
}

pub fn advance(tx: &Transaction<'_>, kind: &str, input: &Command) -> Result<View> {
    let (route, step) = load(tx, kind, input.activity)?.ok_or(Conflict::Attempt)?;
    ensure!(step == input.step, Conflict::Attempt);
    ensure!(
        route.moves.get(step) == Some(&input.played),
        Conflict::IllegalMove
    );
    let next = (step + 2).min(route.moves.len());
    let mut reply = project(&route, next)?;
    reply.playback = Some(Playback {
        before: chess::fen(&chess::board_at(&route, step)?),
        moves: route.moves[step..next].to_vec(),
    });
    tx.execute(
        "UPDATE tactic_correction SET step=?3 WHERE kind=?1 AND activity=?2",
        (kind, input.activity, next),
    )?;
    tx.execute(
        "INSERT INTO tactic_correction_receipt VALUES(?1,?2,?3,?4,?5)",
        (
            kind,
            input.activity,
            step,
            &input.played,
            serde_json::to_string(&reply)?,
        ),
    )?;
    Ok(reply)
}
