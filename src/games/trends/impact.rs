//! Addressed Games reporting. Exercise availability never determines a miss.
//! Only the separate background dispatcher requests a mainline.
use super::{RevisionChanged, basis, date_refresh_due};
use crate::{
    chess::Route, evaluation, games, optional_read::Unavailable, tactic_worker_protocol::Score,
};
use anyhow::{Result, ensure};
use chrono::{Days, NaiveDate};
use pgn_reader::shakmaty::Color;
use rusqlite::{Connection, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const MAJOR: f64 = 20.;
const RULES: i64 = 1;
const MAX_MISSES: usize = 4096;

#[derive(Deserialize)]
pub(crate) struct Query {
    dataset: String,
    revision: i64,
    end: String,
}

#[derive(Default)]
struct Summary {
    found: usize,
    missed: usize,
    equivalent: usize,
    scored: usize,
    sum: f64,
    // One strongest measured loss per game even across several families.
    largest: BTreeMap<String, (f64, &'static str)>,
}

impl Summary {
    fn score(&mut self, game: &str, swing: f64, result: &'static str) {
        self.scored += 1;
        self.sum += swing;
        if swing >= MAJOR {
            let best = self
                .largest
                .entry(game.to_owned())
                .or_insert((swing, result));
            best.0 = best.0.max(swing);
        }
    }
    fn row(&self, motif: &str) -> Value {
        let games = |outcome: &str| {
            self.largest
                .values()
                .filter(|(_, result)| *result == outcome)
                .count()
        };
        json!({"motif":motif,"found":self.found,"missed":self.missed,"equivalent":self.equivalent,
            "scored":self.scored,"major":self.largest.len(),"wins":games("win"),"losses":games("loss"),
            "draws":games("draw"),"unknown":games("unknown"),
            "average_swing":(self.scored>0).then(|| (self.sum/self.scored as f64).min(100.))})
    }
}

#[derive(Serialize)]
struct Candidate<'a> {
    dataset: &'a str,
    game: String,
    ply: usize,
    motif: String,
    played_day: String,
    puzzle: String,
    revision: String,
    swing: Option<f64>,
    major: bool,
    result: &'static str,
}

// A detector comparison is usable only for the same accepted revision and
// exact move pair. A retained exercise link can outlive a detector revision.
const MATCHES: &str = "
 LEFT JOIN missed_game_tactics m ON m.game_id=f.game AND m.ply=f.ply
    AND m.played=f.played AND m.movement=f.solution
 LEFT JOIN trend_impact i ON i.game=f.game AND i.ply=f.ply AND i.revision=f.revision
    AND i.played=f.played AND i.solution=f.solution AND i.rules=?1";

pub(crate) fn browse(db: &mut Connection, q: Query) -> Result<Value> {
    let tx = db.transaction()?;
    let revision = basis(&tx, &q.dataset)?;
    ensure!(q.revision == revision, RevisionChanged);
    let end = q.end.parse::<NaiveDate>()?;
    let start = end
        .checked_sub_days(Days::new(29))
        .ok_or(Unavailable)?
        .to_string();
    let end = end.to_string();
    let (games, complete): (usize, usize) = tx.query_row(
        "SELECT coalesce(sum(games),0),coalesce(sum(complete),0)
        FROM trend_coverage WHERE day BETWEEN ? AND ?",
        (&start, &end),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut stats = BTreeMap::<String, Summary>::new();
    stats.insert(String::new(), Summary::default());
    let mut daily = tx.prepare(
        "SELECT motif,sum(found),sum(missed),sum(equivalent) FROM trend_daily
        WHERE day BETWEEN ? AND ? AND found+missed+equivalent>0 GROUP BY motif",
    )?;
    let mut days = daily.query((&start, &end))?;
    while let Some(r) = days.next()? {
        let motif: String = r.get(0)?;
        for key in [String::new(), motif] {
            let s = stats.entry(key).or_default();
            s.found += r.get::<_, usize>(1)?;
            s.missed += r.get::<_, usize>(2)?;
            s.equivalent += r.get::<_, usize>(3)?;
        }
    }
    ensure!(
        stats[""].missed <= MAX_MISSES && stats.len() <= 10,
        Unavailable
    );
    let mut query = tx.prepare(&format!(
        "SELECT f.day,f.game,f.ply,f.motif,g.learner_color,g.outcome,
        CASE WHEN f.revision=m.revision THEN m.chosen_cp END,m.played_cp,i.swing,e.puzzle,e.version
        FROM trend_fact f INDEXED BY trend_outcome CROSS JOIN games g ON g.id=f.game
        {MATCHES}
        LEFT JOIN game_review_exercise e ON e.game=m.game_id AND e.ply=m.ply
        WHERE f.first=1 AND f.outcome='missed' AND f.day BETWEEN ?2 AND ?3
        ORDER BY f.day DESC,f.game DESC,f.ply DESC LIMIT ?4"
    ))?;
    let mut rows = query.query(params![RULES, start, end, MAX_MISSES + 1])?;
    let mut pools = BTreeMap::<String, Vec<Candidate>>::new();
    let mut count = 0;
    while let Some(r) = rows.next()? {
        count += 1;
        let game: String = r.get(1)?;
        let motif: String = r.get(3)?;
        let color = games::color(&r.get::<_, String>(4)?)?;
        let result = match (r.get::<_, String>(5)?.as_str(), color) {
            ("1-0", Color::White) | ("0-1", Color::Black) => "win",
            ("1-0" | "0-1", _) => "loss",
            ("1/2-1/2", _) => "draw",
            _ => "unknown",
        };
        let swing = match (r.get::<_, Option<i64>>(6)?, r.get::<_, Option<i64>>(7)?) {
            (Some(chosen), Some(played)) => {
                Some((evaluation::chances(chosen) - evaluation::chances(played)).max(0.))
            }
            _ => r.get(8)?,
        };
        if let Some(value) = swing {
            for key in ["", motif.as_str()] {
                stats
                    .get_mut(key)
                    .ok_or(Unavailable)?
                    .score(&game, value, result);
            }
        }
        if let (Some(puzzle), Some(version)) = (
            r.get::<_, Option<String>>(9)?,
            r.get::<_, Option<String>>(10)?,
        ) {
            pools.entry(motif.clone()).or_default().push(Candidate {
                dataset: &q.dataset,
                game,
                ply: r.get(2)?,
                motif,
                played_day: r.get(0)?,
                puzzle,
                revision: version,
                swing,
                major: swing.is_some_and(|s| s >= MAJOR),
                result,
            });
        }
    }
    ensure!(count == stats[""].missed, Unavailable);
    let mut candidates = Vec::new();
    for (_, mut pool) in pools {
        // Keep space for unscored losses and draws even in dense families.
        // Stable sort preserves newest first among tied scored or unseen moves.
        pool.sort_by(|a, b| {
            b.swing
                .partial_cmp(&a.swing)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let (unscored, other): (Vec<_>, Vec<_>) = pool
            .into_iter()
            .partition(|c| c.swing.is_none() && matches!(c.result, "loss" | "draw"));
        let mut games = BTreeSet::new();
        let mut puzzles = BTreeSet::new();
        let mut distinct = |c: &Candidate<'_>| {
            if games.contains(&c.game) || puzzles.contains(&c.puzzle) {
                return false;
            }
            games.insert(c.game.clone());
            puzzles.insert(c.puzzle.clone());
            true
        };
        let mut other = other.into_iter();
        let mut unscored = unscored.into_iter();
        let mut selected = Vec::with_capacity(40);
        selected.extend(other.by_ref().filter(&mut distinct).take(20));
        // Only distinct additions consume a reserved slot. Keep looking past
        // collisions with higher-ranked games and shared puzzles.
        selected.extend(unscored.by_ref().filter(&mut distinct).take(10));
        let remaining = 40 - selected.len();
        selected.extend(other.chain(unscored).filter(distinct).take(remaining));
        candidates.extend(
            selected
                .into_iter()
                .map(serde_json::to_value)
                .collect::<serde_json::Result<Vec<_>>>()?,
        );
    }
    let rows: Vec<_> = stats.iter().map(|(motif, s)| s.row(motif)).collect();
    Ok(
        json!({"dataset":q.dataset,"revision":revision,"start":start,"end":end,"games":games,"complete":complete,"rows":rows,"candidates":candidates}),
    )
}

#[derive(Clone)]
pub(crate) struct Cursor(String, String, usize);
pub(crate) struct Work {
    pub(crate) game: String,
    pub(crate) mate: bool,
    pub(crate) ply: usize,
    pub(crate) played: String,
    pub(crate) solution: String,
    day: String,
    revision: i64,
    failures: i64,
    dataset: String,
}
pub(crate) struct Evaluation {
    pub(crate) learner: Color,
    pub(crate) played: Score,
    pub(crate) solution: Score,
    pub(crate) engine: String,
}

pub(crate) fn pick(
    db: &Connection,
    now: i64,
    cursor: Option<Cursor>,
) -> Result<(Option<Work>, Option<Cursor>)> {
    if date_refresh_due(db)? {
        return Ok((None, cursor));
    }
    let Cursor(day, game, ply) =
        cursor.unwrap_or_else(|| Cursor("9999-12-31".into(), "~".into(), 1024));
    let mut query = db.prepare(&format!(
        "SELECT f.day,f.game,f.ply,f.played,f.solution,f.revision,f.motif,
        (m.revision IS f.revision AND m.played_cp IS NOT NULL AND m.chosen_cp IS NOT NULL)
          OR i.swing IS NOT NULL OR coalesce(i.retry_at,0)>?5,coalesce(i.failures,0)
        FROM trend_fact f INDEXED BY trend_outcome {MATCHES}
        WHERE f.first=1 AND f.outcome='missed' AND f.day>='2026-09-01'
            AND (f.day,f.game,f.ply)<(?2,?3,?4)
        ORDER BY f.day DESC,f.game DESC,f.ply DESC LIMIT 128"
    ))?;
    let mut rows = query.query(params![RULES, day, game, ply, now])?;
    let mut next = None;
    let mut scanned = 0;
    while let Some(r) = rows.next()? {
        scanned += 1;
        let day: String = r.get(0)?;
        let game: String = r.get(1)?;
        let ply: usize = r.get(2)?;
        next = Some(Cursor(day.clone(), game.clone(), ply));
        if r.get::<_, bool>(7)? {
            continue;
        }
        let work = Work {
            game,
            day,
            ply,
            played: r.get(3)?,
            solution: r.get(4)?,
            revision: r.get(5)?,
            mate: r.get::<_, String>(6)? == "Mate",
            failures: r.get(8)?,
            dataset: crate::db::dataset(db)?,
        };
        return Ok((Some(work), next));
    }
    Ok((None, if scanned == 128 { next } else { None }))
}

/// Hydrate only after the runner has checked scope in this same snapshot.
pub(crate) fn hydrate(db: &Connection, work: &Work) -> Result<(Route, Color)> {
    let (line, learner) = games::book_game(db, &work.game)?;
    Ok((line.route(), learner))
}

pub(crate) fn apply(
    tx: &Transaction<'_>,
    work: &Work,
    score: Option<Evaluation>,
    now: i64,
) -> Result<()> {
    if date_refresh_due(tx)? || crate::db::dataset(tx)? != work.dataset {
        return Ok(());
    }
    let current = tx
        .prepare(
            "SELECT 1 FROM trend_fact WHERE game=? AND ply=? AND first=1 AND outcome='missed'
        AND revision=? AND played=? AND solution=? AND day=?",
        )?
        .exists(params![
            work.game,
            work.ply,
            work.revision,
            work.played,
            work.solution,
            work.day
        ])?;
    if !current {
        return Ok(());
    }
    let (swing, engine, depth, retry, failures) = match score {
        Some(frame) => {
            let value = |s| evaluation::winning_chances(frame.learner, s);
            (
                Some((value(frame.solution) - value(frame.played)).max(0.)),
                Some(frame.engine),
                Some(12),
                0,
                0,
            )
        }
        None => {
            let failures = (work.failures + 1).min(10);
            (
                None,
                None,
                None,
                now + (60i64 << failures).min(86400),
                failures,
            )
        }
    };
    tx.execute("INSERT INTO trend_impact(game,ply,revision,played,solution,rules,engine,depth,swing,retry_at,failures)
        VALUES(?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(game,ply) DO UPDATE SET
        revision=excluded.revision,played=excluded.played,solution=excluded.solution,rules=excluded.rules,
        engine=excluded.engine,depth=excluded.depth,swing=excluded.swing,retry_at=excluded.retry_at,failures=excluded.failures
        WHERE trend_impact.swing IS NULL OR (trend_impact.revision,trend_impact.played,trend_impact.solution,trend_impact.rules)
        <> (excluded.revision,excluded.played,excluded.solution,excluded.rules)",
        params![work.game,work.ply,work.revision,work.played,work.solution,RULES,engine,depth,swing,retry,failures])?;
    Ok(())
}

#[cfg(test)]
mod tests;
