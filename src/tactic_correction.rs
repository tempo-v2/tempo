//! Ungraded practice of the remaining issued tactic solution.
use crate::{
    chess,
    study::{Conflict, CorrectionPlayback, CorrectionView},
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde::Deserialize;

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

fn project(route: &chess::Route, step: usize) -> Result<CorrectionView> {
    Ok(CorrectionView {
        step,
        fen: chess::fen(&chess::board_at(route, step)?),
        guide: route.moves.get(step).cloned(),
        last_move: step
            .checked_sub(1)
            .and_then(|p| route.moves.get(p).cloned()),
        playback: None,
    })
}

pub fn view(db: &Connection, kind: &str, id: i64, initial: bool) -> Result<Option<CorrectionView>> {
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

pub fn replay(tx: &Transaction<'_>, kind: &str, input: &Command) -> Result<bool> {
    let saved: Option<String> = tx.query_row(
        "SELECT played FROM tactic_correction_receipt WHERE kind=?1 AND activity=?2 AND step=?3",
        (kind, input.activity, input.step), |r| r.get(0),
    ).optional()?;
    if let Some(played) = saved {
        ensure!(played == input.played, Conflict::Submission);
        return Ok(true);
    }
    Ok(false)
}

pub fn retained(db: &Connection, kind: &str, activity: i64, step: usize) -> Result<CorrectionView> {
    let reply: String = db.query_row(
        "SELECT reply FROM tactic_correction_receipt WHERE kind=?1 AND activity=?2 AND step=?3
         AND length(CAST(reply AS BLOB))<=2097152",
        (kind, activity, step), |r| r.get(0),
    )?;
    Ok(serde_json::from_str(&reply)?)
}

pub fn advance(tx: &Transaction<'_>, kind: &str, input: &Command) -> Result<CorrectionView> {
    let (route, step) = load(tx, kind, input.activity)?.ok_or(Conflict::Attempt)?;
    ensure!(step == input.step, Conflict::Attempt);
    ensure!(
        route.moves.get(step) == Some(&input.played),
        Conflict::IllegalMove
    );
    let next = (step + 2).min(route.moves.len());
    let mut reply = project(&route, next)?;
    reply.playback = Some(CorrectionPlayback {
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

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    #[test]
    fn cursor_uses_only_its_own_storage() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = crate::db::Database::init(&directory.path().join("correction.sqlite3"))?;
        let fen = chess::fen(&chess::position("")?);
        let moves = ["e2e4", "e7e5", "g1f3"].map(String::from);
        start(&db, "puzzle", 9, &fen, &moves, false)?;
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|event: AuthContext<'_>| match event.action {
            AuthAction::Read { table_name, .. }
            | AuthAction::Insert { table_name }
            | AuthAction::Update { table_name, .. }
            | AuthAction::Delete { table_name }
                if !matches!(
                    table_name,
                    "tactic_correction" | "tactic_correction_receipt"
                ) =>
            {
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }));
        for (step, played) in [(0, "e2e4"), (2, "g1f3")] {
            let input = Command {
                dataset: "fixture".into(),
                activity: 9,
                step,
                played: played.into(),
            };
            let tx = db.transaction()?;
            let reply = advance(&tx, "puzzle", &input)?;
            tx.commit()?;
            let changes = db.total_changes();
            let tx = db.transaction()?;
            assert!(replay(&tx, "puzzle", &input)?);
            let replayed = retained(&tx, "puzzle", input.activity, input.step)?;
            assert_eq!(
                serde_json::to_value(reply)?,
                serde_json::to_value(replayed)?
            );
            tx.commit()?;
            assert_eq!(db.total_changes(), changes);
        }
        assert!(!pending(&db, "puzzle", 9)?);
        Ok(())
    }
}

/// For a disclosed decision only. The immutable snapshot has the same
/// address for its entire lifetime, including after the cursor completes.
pub(crate) fn original(db: &Connection, kind: &str, id: i64) -> Result<Option<chess::Route>> {
    let row: Option<(String, String, usize)> = db.query_row(
        "SELECT fen,moves,total FROM tactic_correction WHERE kind=?1 AND activity=?2
         AND octet_length(fen) BETWEEN 1 AND 256 AND octet_length(moves) BETWEEN 1 AND 16384",
        (kind, id), |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional()?;
    let Some((fen, encoded, total)) = row else { return Ok(None); };
    let moves: Vec<String> = serde_json::from_str(&encoded)?;
    ensure!(moves.len() == total && (1..=chess::MAX_PLIES).contains(&total));
    Ok(Some(chess::Route { fen, moves }))
}
