//! Games projection of accepted tactic findings. Browsing never advances analysis.
use super::report_positions::{Address, Report};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

const PAGE_SIZE: usize = 25;

/// Test a verified miss against prior misses, independent of arrival order.
pub(crate) fn eligible_mate(tx: &Transaction<'_>, game: &str, ply: usize) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM game_mate_findings
         WHERE game_id=?1 AND ply<?2 AND outcome!='played')",
        params![game, ply], |row| row.get(0),
    )?)
}

pub(crate) struct Finding<'a> {
    pub game: &'a str,
    pub ply: usize,
    pub played: &'a str,
    pub motif: &'a str,
    pub continuation: &'a [String],
}

#[derive(Clone, Copy)]
pub(crate) enum Verdict {
    Mate,
    Material { revision: i64, scores: Option<MaterialScores> },
}

#[derive(Clone, Copy)]
pub(crate) struct MaterialScores {
    pub played: Option<i64>,
    pub chosen: i64,
    pub best: i64,
}

pub(crate) fn publish(
    tx: &Transaction<'_>,
    finding: Finding<'_>,
    verdict: Verdict,
) -> Result<usize> {
    let Finding {
        game,
        ply,
        played,
        motif,
        continuation,
    } = finding;
    let root = continuation
        .first()
        .ok_or_else(|| anyhow::anyhow!("Missing suggested tactic move"))?;
    ensure!(
        played != root && continuation.len() <= crate::chess::exchanges::MAX_PLIES,
        "Invalid missed tactic"
    );
    let (mate, revision, scores) = match verdict {
        Verdict::Mate => (true, 1, None),
        Verdict::Material { revision, scores } => (false, revision, scores),
    };
    let written = tx.execute(
        "INSERT INTO missed_game_tactics
         (game_id,ply,revision,mate,played,movement,motif,continuation,played_cp,chosen_cp,best_cp)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
         ON CONFLICT(game_id,ply) DO UPDATE SET revision=excluded.revision,mate=excluded.mate,
            played=excluded.played,movement=excluded.movement,motif=excluded.motif,
            continuation=excluded.continuation,played_cp=excluded.played_cp,
            chosen_cp=excluded.chosen_cp,best_cp=excluded.best_cp
         WHERE excluded.mate>mate OR (excluded.mate=mate AND excluded.revision>revision)",
        params![
            game,
            ply,
            revision,
            mate,
            played,
            root,
            motif,
            serde_json::to_string(continuation)?,
            scores.as_ref().and_then(|s| s.played),
            scores.as_ref().map(|s| s.chosen),
            scores.as_ref().map(|s| s.best)
        ],
    )?;
    clear_exercise_link(tx, game, ply, written)?;
    Ok(written)
}

fn clear_exercise_link(tx: &Transaction<'_>, game: &str, ply: usize, written: usize) -> Result<()> {
    if written > 0 && crate::db::Database::version(tx)? >= crate::db::GAME_MATERIAL_VERDICT_SCHEMA {
        tx.execute("DELETE FROM game_review_exercise WHERE game=?1 AND ply=?2", params![game, ply])?;
    }
    Ok(())
}

pub(crate) fn withdraw(tx: &Transaction<'_>, game: &str, ply: usize, revision: i64) -> Result<()> {
    let written = tx.execute(
        "DELETE FROM missed_game_tactics WHERE game_id=?1 AND ply=?2 AND revision<=?3 AND mate=0",
        params![game, ply, revision],
    )?;
    clear_exercise_link(tx, game, ply, written)
}

pub(crate) fn withdraw_material_review(
    tx: &Transaction<'_>, game: &str, ply: usize,
) -> Result<()> {
    super::reconcile_material_review(tx, game, ply, None, None)?;
    withdraw_for_mate(tx, game, ply)
}

pub(crate) fn withdraw_for_mate(tx: &Transaction<'_>, game: &str, ply: usize) -> Result<()> {
    let written = tx.execute(
        "DELETE FROM missed_game_tactics WHERE game_id=?1 AND ply=?2 AND mate=0",
        params![game, ply],
    )?;
    clear_exercise_link(tx, game, ply, written)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Query {
    dataset: String,
    after_game: Option<String>,
    after_ply: Option<usize>,
}

#[derive(Serialize)]
pub(crate) struct Page {
    dataset: String,
    rows: Vec<Row>,
    more: bool,
}

#[derive(Serialize)]
struct Row {
    id: String,
    white: String,
    black: String,
    ply: usize,
    played: String,
    movement: String,
    motif: String,
    continuation: Vec<String>,
    played_cp: Option<i64>,
    chosen_cp: Option<i64>,
    best_cp: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exercise: Option<Exercise>,
    #[serde(skip_serializing_if = "Option::is_none")]
    material_gain: Option<i16>,
}

#[derive(Serialize)]
struct Exercise {
    puzzle: String,
    revision: String,
}

/// A withdrawn training occurrence leaves its analysis and gain intact.
pub(crate) fn detach_exercise(tx: &Transaction<'_>, game: &str, ply: usize) -> Result<()> {
    tx.execute(
        "UPDATE game_review_exercise SET puzzle=NULL,version=NULL
         WHERE game=?1 AND ply=?2 AND puzzle IS NOT NULL",
        params![game, ply],
    )?;
    Ok(())
}

pub(crate) fn attach_exercise(
    tx: &Transaction<'_>, game: &str, ply: usize, key: &str, version: &str, gain: Option<i16>,
) -> Result<()> {
    tx.execute(
        "INSERT INTO game_review_exercise VALUES(?1,?2,?3,?4,?5)
         ON CONFLICT(game,ply) DO UPDATE SET puzzle=excluded.puzzle,version=excluded.version,
             material_gain=excluded.material_gain
         WHERE (game_review_exercise.puzzle,game_review_exercise.version,game_review_exercise.material_gain)
             IS NOT (excluded.puzzle,excluded.version,excluded.material_gain)",
        params![game, ply, key, version, gain],
    )?;
    Ok(())
}

pub(crate) fn save_material_gain(
    tx: &Transaction<'_>, game: &str, ply: usize, gain: i16,
) -> Result<()> {
    tx.execute(
        "INSERT INTO game_review_exercise(game,ply,material_gain) VALUES(?1,?2,?3)
         ON CONFLICT(game,ply) DO UPDATE SET material_gain=excluded.material_gain",
        params![game, ply, gain],
    )?;
    Ok(())
}

/// Link a compatible Games finding to the published practice exercise.
/// A failed optional link can be rolled back without retiring the exercise.
pub(crate) fn link_material_exercise(
    tx: &Transaction<'_>, game: &str, ply: usize, revision: i64, roots: &[String],
    exercise: &crate::full_line::PublishedExercise, demonstration: Option<(&[String], i16)>,
) -> Result<()> {
    optional_review_projection(tx, || {
        let finding: Option<(String, String)> = tx.query_row(
            "SELECT movement,continuation FROM missed_game_tactics
             WHERE game_id=?1 AND ply=?2 AND revision=?3 AND mate=0",
            params![game, ply, revision], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        let Some((root, route)) = finding else {
            return Ok(());
        };
        let matching_demo = demonstration.map(|(moves, _)| serde_json::to_string(moves)).transpose()?;
        if roots.contains(&root) && matching_demo.as_ref().is_none_or(|moves| *moves == route) {
            attach_exercise(tx, game, ply, exercise.key(), exercise.version(), demonstration.map(|(_, gain)| gain))?;
        }
        Ok(())
    })
}

/// Link retained qualification without replacing a newer Games verdict.
pub(crate) fn project_retained_material(
    tx: &Transaction<'_>, game: &str, ply: usize, played: &str, motif: &str,
    exercise: &crate::full_line::PublishedExercise,
) -> Result<()> {
    optional_review_projection(tx, || {
        if material_verdict_revision(tx, game, ply)? == 0 {
            project_saved_exercise(tx, game, ply, played, motif, exercise, false)?;
        }
        Ok(())
    })
}

pub(crate) fn project_retained_fork_review(
    tx: &Transaction<'_>, game: &str, ply: usize,
    verified: Option<(crate::chess::forks::ForkPiece, &str)>, better: Option<&str>,
    lesson_published: bool,
) -> Result<()> {
    let project = || -> Result<()> {
        if material_verdict_revision(tx, game, ply)? == 0 {
            if let Some((piece, movement)) = verified {
                super::publish_fork_review(tx, game, ply, piece, movement)?;
            }
            if let Some(movement) = better {
                super::publish_better_capture(tx, game, ply, movement)?;
            }
        }
        Ok(())
    };
    if lesson_published { optional_review_projection(tx, project) } else { project() }
}

fn optional_review_projection(tx: &Transaction<'_>, project: impl FnOnce() -> Result<()>) -> Result<()> {
    tx.execute_batch("SAVEPOINT game_review_link")?;
    if let Err(error) = project() {
        tx.execute_batch("ROLLBACK TO game_review_link; RELEASE game_review_link")?;
        eprintln!("Game tactic published without its optional Games review projection: {error:#}");
    } else {
        tx.execute_batch("RELEASE game_review_link")?;
    }
    Ok(())
}

impl Report for Page {
    fn addresses(&self) -> impl Iterator<Item = Address<'_>> {
        self.rows.iter().map(|row| Address {
            game: &row.id,
            ply: row.ply,
            continuation: &row.continuation,
        })
    }
}

pub(crate) fn browse(snapshot: &Connection, query: Query) -> Result<Page> {
    let dataset = crate::db::dataset(snapshot)?;
    ensure!(dataset == query.dataset, super::DatasetChanged);
    ensure!(
        query.after_game.is_some() == query.after_ply.is_some(),
        "Incomplete tactic cursor"
    );
    let after = query.after_game.unwrap_or_default();
    let ply = query.after_ply.unwrap_or(0);
    ensure!(
        after.len() <= 128 && ply < crate::chess::MAX_PLIES,
        "Invalid tactic cursor"
    );
    let mut stmt = snapshot.prepare(
        "SELECT f.game_id,substr(g.white,1,128),substr(g.black,1,128),f.ply,f.played,
                f.movement,f.motif,f.continuation,f.played_cp,f.chosen_cp,f.best_cp,e.puzzle,e.version,e.material_gain
         FROM missed_game_tactics f CROSS JOIN games g ON g.id=f.game_id
         LEFT JOIN game_review_exercise e ON e.game=f.game_id AND e.ply=f.ply
         WHERE (f.game_id,f.ply)>(?1,?2) ORDER BY f.game_id,f.ply LIMIT ?3",
    )?;
    let raw = stmt
        .query_map(params![after, ply, PAGE_SIZE + 1], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get::<_, String>(7)?,
                r.get(8)?,
                r.get(9)?,
                r.get(10)?,
                r.get::<_, Option<String>>(11)?,
                r.get::<_, Option<String>>(12)?,
                r.get(13)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let more = raw.len() > PAGE_SIZE;
    let rows = raw
        .into_iter()
        .take(PAGE_SIZE)
        .map(
            |(
                id,
                white,
                black,
                ply,
                played,
                movement,
                motif,
                continuation,
                played_cp,
                chosen_cp,
                best_cp,
                puzzle,
                revision,
                material_gain,
            )| {
                Ok(Row {
                    id,
                    white,
                    black,
                    ply,
                    played,
                    movement,
                    motif,
                    continuation: serde_json::from_str(&continuation)?,
                    played_cp,
                    chosen_cp,
                    best_cp,
                    exercise: puzzle.zip(revision).map(|(puzzle, revision)| Exercise { puzzle, revision }),
                    material_gain,
                })
            },
        )
        .collect::<Result<_>>()?;
    Ok(Page {
        dataset,
        rows,
        more,
    })
}

/// The latest accepted verdict, including a verdict with no published content.
pub(crate) fn material_verdict_revision(
    db: &rusqlite::Connection,
    game: &str,
    ply: usize,
) -> anyhow::Result<i64> {
    if crate::db::Database::version(db)? < crate::db::GAME_MATERIAL_VERDICT_SCHEMA {
        return Ok(0);
    }
    Ok(db.query_row(
        "SELECT coalesce((SELECT revision FROM game_material_review_verdicts WHERE game_id=?1 AND ply=?2), 0)",
        rusqlite::params![game, ply],
        |row| row.get(0),
    )?)
}

pub(crate) fn accept_material_verdict(
    tx: &rusqlite::Transaction<'_>,
    game: &str,
    ply: usize,
    revision: i64,
) -> anyhow::Result<()> {
    tx.execute(
        "INSERT INTO game_material_review_verdicts(game_id,ply,revision) VALUES(?1,?2,?3)
         ON CONFLICT(game_id,ply) DO UPDATE SET revision=excluded.revision
         WHERE excluded.revision>revision",
        rusqlite::params![game, ply, revision],
    )?;
    Ok(())
}

/// Reconcile an already accepted exercise without manufacturing engine scores.
pub(crate) fn project_saved_exercise(
    tx: &Transaction<'_>, game: &str, ply: usize, played: &str, motif: &str,
    exercise: &crate::full_line::PublishedExercise, mate: bool,
) -> Result<()> {
    let found = exercise.branches().iter().any(|branch| branch.moves[0] == played);
    let continuation = &exercise.route().moves;
    let movement = &continuation[0];
    let encoded = serde_json::to_string(continuation)?;
    let exact: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM missed_game_tactics WHERE game_id=?1 AND ply=?2
            AND movement=?3 AND mate=?4 AND played=?5 AND continuation=?6)",
        params![game, ply, movement, mate, played, encoded], |row| row.get(0),
    )?;
    if !exact || found {
        tx.execute(
            "INSERT INTO archived_review_only_game_tactics SELECT * FROM missed_game_tactics WHERE game_id=?1 AND ply=?2",
            params![game, ply],
        )?;
        tx.execute("DELETE FROM missed_game_tactics WHERE game_id=?1 AND ply=?2", params![game, ply])?;
    }
    if !found {
        if !exact {
            let verdict = if mate { Verdict::Mate } else { Verdict::Material { revision: 1, scores: None } };
            publish(tx, Finding { game, ply, played, motif, continuation }, verdict)?;
        } else {
            tx.execute(
                "UPDATE missed_game_tactics SET motif=?3 WHERE game_id=?1 AND ply=?2 AND motif IS NOT ?3",
                params![game, ply, motif],
            )?;
        }
        attach_exercise(tx, game, ply, exercise.key(), exercise.version(), None)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{chess::Route, db, full_line::PublishedExercise};

    #[test]
    fn retained_review_rewording_preserves_accepted_scores() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = db::Database::init(&dir.path().join("retained-wording.sqlite3"))?;
        let exercise = PublishedExercise::from_source("game", "saved", "selected".into(), Route {
            fen: "6k1/8/4p3/3q4/8/8/8/3R2K1 w - - 0 1".into(),
            moves: vec!["d1d5".into()],
        })?;
        let tx = db.transaction()?;
        let game = "retained-wording";
        super::super::test_puzzle_game(&tx, game, None)?;
        let continuation = &exercise.route().moves;
        publish(&tx, Finding { game, ply: 0, played: "g1f1", motif: "Fork", continuation },
            Verdict::Material {
                revision: 1, scores: Some(MaterialScores { played: Some(20), chosen: 400, best: 400 }),
            })?;
        project_saved_exercise(&tx, game, 0, "g1f1", "Queen fork", &exercise, false)?;
        tx.commit()?;

        let dataset = db::dataset(&db)?;
        let rows = browse(&mut db, Query { dataset, after_game: None, after_ply: None })?.rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].motif, "Queen fork");
        assert_eq!((rows[0].played_cp, rows[0].chosen_cp, rows[0].best_cp), (Some(20), Some(400), Some(400)));
        assert_eq!(rows[0].exercise.as_ref().unwrap().revision, exercise.version());
        assert_eq!(db.query_row("SELECT count(*) FROM archived_review_only_game_tactics", [],
            |row| row.get::<_, i64>(0))?, 0);
        Ok(())
    }

    #[test]
    fn retained_review_browse_uses_the_selected_exercise_continuation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = db::Database::init(&dir.path().join("retained-review.sqlite3"))?;
        let fen = "6k1/8/4p3/3q4/8/8/8/3R2K1 w - - 0 1";
        let exercise = PublishedExercise::from_source("game", "saved", "selected".into(), Route {
            fen: fen.into(),
            moves: vec!["d1d5".into()],
        })?;
        let tx = db.transaction()?;
        let game = "same-root";
        super::super::test_puzzle_game(&tx, game, None)?;
        let old = ["d1d5".into(), "e6d5".into(), "g1f2".into()];
        publish(
            &tx, Finding {
                game, ply: 0, played: "g1f1", motif: "Winning trade", continuation: &old,
            }, Verdict::Material { revision: 1, scores: Some(MaterialScores { played: Some(20), chosen: 400, best: 400 }) },
        )?;
        project_saved_exercise(&tx, game, 0, "g1f1", "Winning trade", &exercise, false)?;
        tx.commit()?;

        let archived: String = db.query_row(
            "SELECT continuation FROM archived_review_only_game_tactics WHERE game_id=?1 AND ply=0",
            [game], |row| row.get(0),
        )?;
        assert_eq!(serde_json::from_str::<Vec<String>>(&archived)?, old);
        let dataset = db::dataset(&db)?;
        let rows = browse(&mut db, Query { dataset, after_game: None, after_ply: None })?.rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].continuation, exercise.route().moves);
        assert_eq!(rows[0].exercise.as_ref().unwrap().revision, exercise.version());
        assert_eq!(rows[0].chosen_cp, None);
        assert!(!db.query_row(
            "SELECT mate FROM missed_game_tactics WHERE game_id=?1 AND ply=0", [game], |row| row.get::<_, bool>(0),
        )?, "A retained material finding has no scores and still cannot claim mate precedence");
        Ok(())
    }
}
