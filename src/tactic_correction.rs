//! Ungraded practice of the remaining issued tactic solution.
use crate::{chess, study::Conflict};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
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

pub fn apply(db: &mut Connection, input: Command, kind: &str, study: bool) -> Result<View> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    crate::study::check_dataset(Some(&input.dataset), &crate::db::dataset(&tx)?)?;
    if kind == "puzzle" {
        crate::full_line_store::check_surface(
            &tx,
            input.activity,
            if study {
                crate::full_line::Surface::Study
            } else {
                crate::full_line::Surface::Tactics
            },
        )?;
    }
    if let Some((played,reply)) = tx.query_row("SELECT played,reply FROM tactic_correction_receipt WHERE kind=?1 AND activity=?2 AND step=?3",
        (kind,input.activity,input.step), |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).optional()? {
        ensure!(played == input.played, Conflict::Submission);
        return Ok(serde_json::from_str(&reply)?);
    }
    if study {
        let attempt = if kind == "answer" {
            input.activity
        } else {
            crate::full_line_store::review_for_play(&tx, input.activity)?
                .ok_or(Conflict::Attempt)?
        };
        ensure!(
            crate::study_store::state(&tx)? == Some(attempt),
            Conflict::Attempt
        );
    }
    let (route, step) = load(&tx, kind, input.activity)?.ok_or(Conflict::Attempt)?;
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
            input.played,
            serde_json::to_string(&reply)?,
        ),
    )?;
    tx.commit()?;
    Ok(reply)
}
