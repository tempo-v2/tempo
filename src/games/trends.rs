//! Games owns occurrence identity, sequence starts and calendar projections.
//! All changes to a fact go through delete + insert so both aggregate deltas fire.
use super::report_positions::{Address, Report};
use anyhow::{Result, ensure};
use chrono::{Days, Local, NaiveDate};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use serde_json::{Value, json};

pub(crate) mod impact;

pub(crate) const INSTALL: &str = include_str!("trends.sql");
const HISTORY_PAGE_DAYS: u64 = 1095;

pub(crate) fn family(label: &str) -> &'static str {
    match label {
        "Mate in 1" | "Mate in 2" | "Mate" => "Mate",
        "Fork" | "Bishop fork" | "Knight fork" | "Rook fork" | "Queen fork" | "Pawn fork"
        | "King fork" => "Fork",
        "Pin" => "Pin",
        "Skewer" => "Skewer",
        "Discovered attack" => "Discovered attack",
        "Discovered check" => "Discovered check",
        "Winning exchange" => "Winning exchange",
        "Hanging piece" => "Hanging piece",
        _ => "Unclassified",
    }
}

pub(crate) fn date(db: &Connection, game: &str, day: Option<NaiveDate>) -> Result<()> {
    let day = day.map(|d| d.to_string()).unwrap_or_default();
    db.execute(
        "INSERT OR IGNORE INTO trend_game(game,day) VALUES(?1,?2)",
        params![game, day],
    )?;
    db.execute(
        "INSERT INTO trend_redate SELECT game,?2 FROM trend_game WHERE game=?1 AND
        (day<>?2 OR EXISTS(SELECT 1 FROM trend_redate WHERE game=?1))
        ON CONFLICT(game) DO UPDATE SET day=excluded.day",
        params![game, day],
    )?;
    Ok(())
}

/// Recheck admission can stop once Games holds an equal or newer
/// definitive result, even if the daily aggregate is still being repaired.
pub(crate) fn settled(db: &Connection, game: &str, ply: usize, revision: i64) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM trend_fact WHERE game=?1 AND ply=?2 AND revision>=?3)
            OR EXISTS(SELECT 1 FROM trend_pending WHERE game=?1 AND ply=?2 AND revision>=?3)",
        params![game, ply, revision],
        |r| r.get(0),
    )?)
}

pub(crate) fn date_refresh_due(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT redating>0 OR EXISTS(SELECT 1 FROM trend_repair)
            OR EXISTS(SELECT 1 FROM trend_pending) FROM trend_head WHERE singleton=1",
        [],
        |r| r.get(0),
    )?)
}

// One receipt per game. OR and set union mirror the idempotent scan
// transitions. No observation is inferred from a later completion signal.
#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ScanRepair {
    legacy_loss: bool,
    mates: bool,
    material: bool,
    plies: BTreeSet<usize>,
}

impl ScanRepair {
    fn decode(payload: Option<String>) -> Result<Self> {
        let Some(payload) = payload else {
            return Ok(Self { legacy_loss: true, ..Self::default() });
        };
        let repair: Self = serde_json::from_str(&payload)?;
        ensure!(repair.plies.last().is_none_or(|ply| *ply < 1024));
        Ok(repair)
    }

    fn save(&self, tx: &Transaction<'_>, game: &str) -> Result<()> {
        tx.execute(
            "INSERT INTO trend_repair(game,scan) VALUES(?1,?2)
             ON CONFLICT(game) DO UPDATE SET scan=excluded.scan",
            params![game, serde_json::to_string(self)?],
        )?;
        Ok(())
    }
}

fn retain_scan(tx: &Transaction<'_>, game: &str, mates: bool, material: bool, plies: &[usize]) -> Result<()> {
    let previous = tx.query_row("SELECT scan FROM trend_repair WHERE game=?1",
        [game], |r| r.get::<_, Option<String>>(0)).optional()?;
    let mut receipt = previous.map(ScanRepair::decode).transpose()?.unwrap_or_default();
    receipt.mates |= mates;
    receipt.material |= material;
    receipt.plies.extend(plies.iter().copied());
    receipt.save(tx, game)
}

pub(crate) fn redate(tx: &Transaction<'_>) -> Result<()> {
    if let Some((game, payload)) = tx
        .query_row("SELECT game,scan FROM trend_repair LIMIT 1", [], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })
        .optional()?
    {
        // Recovery always uses Games' current chronology. A changed day
        // transfers the freshness fence to trend_redate in this transaction.
        date(tx, &game, super::archived_source_day(tx, &game)?)?;
        let mut receipt = ScanRepair::decode(payload)?;
        if receipt.legacy_loss {
            incomplete(tx, &game)?;
        }
        let page: Vec<_> = (0..40).map_while(|_| receipt.plies.pop_first()).collect();
        let last = receipt.plies.is_empty();
        apply_scan(tx, &game, last && receipt.mates, last && receipt.material, &page)?;
        if last {
            tx.execute("DELETE FROM trend_repair WHERE game=?1", [game])?;
        } else {
            receipt.save(tx, &game)?;
        }
        return Ok(());
    }
    // A verdict repair is a single addressed replacement. Keep the receipt
    // and its freshness fence until this transaction commits successfully.
    let pending = tx
        .query_row(
            "SELECT game,ply,revision,played,motif,outcome,solution FROM trend_pending LIMIT 1",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, usize>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                ))
            },
        )
        .optional()?;
    if let Some((game, ply, revision, played, motif, outcome, solution)) = pending {
        let verdict =
            (!outcome.is_empty()).then_some((motif.as_str(), outcome.as_str(), solution.as_str()));
        persist(tx, &game, ply, revision, &played, verdict)?;
        tx.execute(
            "DELETE FROM trend_pending WHERE game=?1 AND ply=?2 AND revision=?3",
            params![game, ply, revision],
        )?;
        return Ok(());
    }
    let Some((game, day)) = tx
        .query_row("SELECT game,day FROM trend_redate LIMIT 1", [], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .optional()?
    else {
        return Ok(());
    };
    let plies = tx
        .prepare("SELECT ply FROM trend_fact WHERE game=?1 AND day<>?2 LIMIT 12")?
        .query_map(params![game, day], |r| r.get::<_, usize>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for ply in &plies {
        replace(tx, &game, *ply, Some(&day), None)?;
    }
    if plies.len() < 12 {
        tx.execute(
            "UPDATE trend_game SET day=?2 WHERE game=?1",
            params![game, day],
        )?;
        tx.execute("DELETE FROM trend_redate WHERE game=?1", [&game])?;
    }
    Ok(())
}

pub(crate) fn incomplete(tx: &Transaction<'_>, game: &str) -> Result<()> {
    tx.execute(
        "UPDATE trend_game SET failed=1,complete=0 WHERE game=?1 AND (failed=0 OR complete<>0)",
        [game],
    )?;
    Ok(())
}

fn complete(db: &Connection, game: &str) -> Result<()> {
    db.execute("UPDATE trend_game SET complete=1 WHERE game=?1 AND complete=0 AND mates AND material AND NOT failed
        AND NOT EXISTS(SELECT 1 FROM trend_wait WHERE game=?1)",[game])?;
    Ok(())
}

pub(crate) fn scan(
    tx: &Transaction<'_>,
    game: &str,
    mates: bool,
    finished: bool,
    plies: impl Iterator<Item = usize>,
) -> Result<()> {
    if crate::db::Database::version(tx)? < 119 {
        return Ok(());
    }
    let plies: Vec<_> = plies.take(41).collect();
    ensure!(plies.len() <= 40 && plies.iter().all(|ply| *ply < 1024));
    let plies = if mates { &[][..] } else { &plies[..] };
    let (mate_end, material_end) = (mates && finished, !mates && finished);
    optional(
        tx,
        game,
        || apply_scan(tx, game, mate_end, material_end, plies),
        || retain_scan(tx, game, mate_end, material_end, plies),
    )
}

fn apply_scan(
    tx: &Transaction<'_>,
    game: &str,
    mate_end: bool,
    material_end: bool,
    plies: &[usize],
) -> Result<()> {
    if !plies.is_empty() {
        let mut insert = tx.prepare(
            "INSERT OR IGNORE INTO trend_wait SELECT ?1,?2 WHERE NOT EXISTS
            (SELECT 1 FROM trend_fact WHERE game=?1 AND ply=?2 AND revision>=2)",
        )?;
        let mut reopened = false;
        for ply in plies {
            reopened |= insert.execute(params![game, ply])? != 0;
        }
        if reopened {
            tx.execute("UPDATE trend_game SET complete=0 WHERE game=?1 AND complete=1", [game])?;
        }
    }
    if mate_end || material_end {
        // Intake itself can be waiting for repair. A zero-row update must
        // retain the completion rather than silently losing it.
        ensure!(tx.execute(
            "UPDATE trend_game SET mates=mates OR ?2,material=material OR ?3 WHERE game=?1",
            params![game, mate_end, material_end],
        )? == 1, "Missing tactical history date");
        complete(tx, game)?;
    }
    Ok(())
}

fn optional(
    tx: &Transaction<'_>,
    game: &str,
    write: impl FnOnce() -> Result<()>,
    repair: impl FnOnce() -> Result<()>,
) -> Result<()> {
    tx.execute_batch("SAVEPOINT trend_projection")?;
    if let Err(e) = write() {
        tx.execute_batch("ROLLBACK TO trend_projection")?;
        eprintln!("Incomplete tactical history for {game}: {e:#}");
        repair()?;
    }
    tx.execute_batch("RELEASE trend_projection")?;
    Ok(())
}

pub(crate) fn intake_date(tx: &Transaction<'_>, game: &str, day: Option<NaiveDate>) -> Result<()> {
    if crate::db::Database::version(tx)? < 119 {
        return Ok(());
    }
    optional(
        tx,
        game,
        || date(tx, game, day),
        || retain_scan(tx, game, false, false, &[]),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Motif {
    Mate,
    Fork,
    Pin,
    Skewer,
    DiscoveredAttack,
    DiscoveredCheck,
    WinningExchange,
    HangingPiece,
}
impl Motif {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Motif::Mate => "Mate",
            Motif::Fork => "Fork",
            Motif::Pin => "Pin",
            Motif::Skewer => "Skewer",
            Motif::DiscoveredAttack => "Discovered attack",
            Motif::DiscoveredCheck => "Discovered check",
            Motif::WinningExchange => "Winning exchange",
            Motif::HangingPiece => "Hanging piece",
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Found,
    Missed,
    Equivalent,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Verdict<'a> {
    pub motif: Motif,
    pub outcome: Outcome,
    pub solution: &'a str,
}

pub(crate) fn record_live(
    tx: &Transaction<'_>,
    game: &str,
    ply: usize,
    revision: i64,
    played: &str,
    verdict: Option<Verdict<'_>>,
) -> Result<()> {
    if crate::db::Database::version(tx)? < 119 {
        return Ok(());
    }
    let value = verdict.map(|v| {
        let motif = v.motif.label();
        let outcome = match v.outcome {
            Outcome::Found => "found",
            Outcome::Missed => "missed",
            Outcome::Equivalent => "equivalent",
        };
        (motif, outcome, v.solution)
    });
    project(tx, game, ply, revision, played, value)
}

// Prior archived motif codes are normalized only during finite conversion.
pub(crate) fn record(
    tx: &Transaction<'_>,
    game: &str,
    ply: usize,
    revision: i64,
    played: &str,
    verdict: Option<(&str, &str, &str)>,
) -> Result<()> {
    let version = crate::db::Database::version(tx)?;
    if version < 118 {
        return Ok(());
    }
    let value = verdict.map(|(m, o, s)| (family(m), o, s));
    if version == 118 {
        // Only the stopped migration installs this table before advancing the version.
        if tx
            .prepare("SELECT 1 FROM sqlite_schema WHERE name='trend_fact'")?
            .exists([])?
        {
            persist(tx, game, ply, revision, played, value)?
        }
        return Ok(());
    }
    project(tx, game, ply, revision, played, value)
}

fn project(
    tx: &Transaction<'_>,
    game: &str,
    ply: usize,
    revision: i64,
    played: &str,
    verdict: Option<(&str, &str, &str)>,
) -> Result<()> {
    optional(
        tx,
        game,
        || persist(tx, game, ply, revision, played, verdict),
        || {
            let (motif, outcome, solution) = verdict.unwrap_or(("", "", ""));
            tx.execute(
                "INSERT INTO trend_pending(game,ply,revision,played,motif,outcome,solution)
             VALUES(?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(game,ply) DO UPDATE SET revision=excluded.revision,
             played=excluded.played,motif=excluded.motif,outcome=excluded.outcome,
             solution=excluded.solution WHERE excluded.revision>trend_pending.revision",
                params![game, ply, revision, played, motif, outcome, solution],
            )?;
            Ok(())
        },
    )
}

fn persist(
    tx: &Transaction<'_>,
    game: &str,
    ply: usize,
    revision: i64,
    played: &str,
    verdict: Option<(&str, &str, &str)>,
) -> Result<()> {
    if revision == 0 && super::missed_tactics::material_verdict_revision(tx, game, ply)? > 0 {
        return Ok(());
    }
    if tx
        .prepare("SELECT 1 FROM trend_fact WHERE game=?1 AND ply=?2 AND revision>=?3")?
        .exists(params![game, ply, revision])?
    {
        return Ok(());
    }
    let (motif, outcome, solution) = verdict.unwrap_or(("", "", ""));
    let day = tx
        .query_row("SELECT day FROM trend_game WHERE game=?1", [game], |r| {
            r.get::<_, String>(0)
        })
        .optional()?;
    let day = match day {
        Some(d) => d,
        None => {
            let d = super::archived_source_day(tx, game)?;
            date(tx, game, d)?;
            d.map(|d| d.to_string()).unwrap_or_default()
        }
    };
    let previous = tx
        .prepare("SELECT 1 FROM trend_fact WHERE game=?1 AND ply=?2-2 AND motif=?3")?
        .exists(params![game, ply, motif])?;
    tx.execute(
        "DELETE FROM trend_fact WHERE game=?1 AND ply=?2",
        params![game, ply],
    )?;
    tx.execute(
        "INSERT INTO trend_fact VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![
            game,
            ply,
            revision,
            played,
            motif,
            outcome,
            solution,
            !previous && !motif.is_empty(),
            day
        ],
    )?;
    if let Some((next, first)) = tx
        .query_row(
            "SELECT motif,first FROM trend_fact WHERE game=?1 AND ply=?2+2 AND motif<>''",
            params![game, ply],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)),
        )
        .optional()?
    {
        if first != (next != motif) {
            replace(tx, game, ply + 2, None, Some(!first))?;
        }
    }
    if revision >= 2
        && tx.execute(
            "DELETE FROM trend_wait WHERE game=?1 AND ply=?2",
            params![game, ply],
        )? != 0
    {
        complete(tx, game)?
    }
    Ok(())
}

fn replace(
    tx: &Transaction<'_>,
    game: &str,
    ply: usize,
    day: Option<&str>,
    first: Option<bool>,
) -> Result<()> {
    let (rev,p,m,o,s,f,d)=tx.query_row("DELETE FROM trend_fact WHERE game=?1 AND ply=?2 RETURNING revision,played,motif,outcome,solution,first,day",
        params![game,ply],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,String>(4)?,r.get::<_,bool>(5)?,r.get::<_,String>(6)?)))?;
    tx.execute(
        "INSERT INTO trend_fact VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![
            game,
            ply,
            rev,
            p,
            m,
            o,
            s,
            first.unwrap_or(f),
            day.unwrap_or(&d)
        ],
    )?;
    Ok(())
}

#[derive(Deserialize)]
pub(crate) struct Query {
    dataset: String,
    start: Option<String>,
    end: Option<String>,
    range: Option<String>,
}
fn basis(db: &Connection, dataset: &str) -> Result<i64> {
    ensure!(dataset == crate::db::dataset(db)?, super::DatasetChanged);
    ensure!(!date_refresh_due(db)?, crate::optional_read::Unavailable);
    Ok(db.query_row(
        "SELECT revision FROM trend_head WHERE singleton=1",
        [],
        |r| r.get(0),
    )?)
}
pub(crate) fn browse(db: &mut Connection, q: Query) -> Result<Value> {
    let tx = db.transaction()?;
    let revision = basis(&tx, &q.dataset)?;
    let today = Local::now().date_naive();
    let end = q
        .end
        .as_deref()
        .map(str::parse::<NaiveDate>)
        .transpose()?
        .unwrap_or(today);
    let earliest: Option<String> = tx.query_row(
        "SELECT min(day) FROM trend_coverage WHERE day>'' AND games>0",
        [],
        |r| r.get(0),
    )?;
    let len = match q.range.as_deref().unwrap_or("all") {
        "30" => 30,
        "90" => 90,
        "365" => 365,
        "all" => HISTORY_PAGE_DAYS,
        _ => anyhow::bail!("Unknown period"),
    };
    let floor = end
        .checked_sub_days(Days::new(len - 1))
        .ok_or_else(|| anyhow::anyhow!("Invalid date"))?;
    let start = q
        .start
        .as_deref()
        .map(str::parse::<NaiveDate>)
        .transpose()?
        .unwrap_or_else(|| {
            if len == HISTORY_PAGE_DAYS {
                earliest
                    .as_deref()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(end)
                    .min(end)
            } else {
                floor
            }
        })
        .max(floor);
    ensure!(start <= end, "Invalid dates");
    let since = start
        .checked_sub_days(Days::new(179))
        .ok_or_else(|| anyhow::anyhow!("Invalid date"))?
        .to_string();
    let end = end.to_string();
    let start = start.to_string();
    let days=tx.prepare("SELECT day,motif,found,missed,equivalent FROM trend_daily
        WHERE day BETWEEN ?1 AND ?2 AND found+missed+equivalent>0 ORDER BY day,motif")?
        .query_map(params![since,end],|r|Ok(json!({"day":r.get::<_,String>(0)?,"motif":r.get::<_,String>(1)?,
            "found":r.get::<_,i64>(2)?,"missed":r.get::<_,i64>(3)?,"equivalent":r.get::<_,i64>(4)?})))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut pending = 0;
    let coverage=tx.prepare("SELECT day,games,complete FROM trend_coverage WHERE day BETWEEN ?1 AND ?2 AND games>0 ORDER BY day")?
        .query_map(params![since,end],|r|{
            let day:String=r.get(0)?;
            let games:i64=r.get(1)?;
            let complete:i64=r.get(2)?;
            if day>=start {pending+=games-complete;}
            Ok(json!({"day":day,"games":games,"complete":complete}))
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
    let undated: i64 = tx.query_row(
        "SELECT coalesce((SELECT games FROM trend_coverage WHERE day=''),0)",
        [],
        |r| r.get(0),
    )?;
    Ok(
        json!({"dataset":q.dataset,"revision":revision,"today":today.to_string(),"earliest":earliest,"start":start,"end":end,"days":days,"coverage":coverage,"pending":pending,"undated":undated}),
    )
}

#[derive(Deserialize)]
pub(crate) struct Page {
    dataset: String,
    start: String,
    end: String,
    motif: Option<String>,
    outcome: Option<String>,
    cursor: Option<String>,
    revision: i64,
}

#[derive(Debug, Serialize)]
pub(crate) struct Opportunities {
    dataset: String,
    revision: i64,
    items: Vec<Opportunity>,
    next: Option<String>,
}

#[derive(Debug, Serialize)]
struct Opportunity {
    game: String,
    ply: usize,
    day: String,
    motif: String,
    outcome: String,
    played: String,
    solution: String,
    white: String,
    black: String,
}

impl Report for Opportunities {
    fn addresses(&self) -> impl Iterator<Item = Address<'_>> {
        self.items.iter().map(|row| Address::root(&row.game, row.ply))
    }
}

pub(crate) fn opportunities(tx: &Connection, q: Page) -> Result<Opportunities> {
    let revision = basis(tx, &q.dataset)?;
    ensure!(revision == q.revision, RevisionChanged);
    ensure!(
        (0..=4000)
            .contains(&(q.end.parse::<NaiveDate>()? - q.start.parse::<NaiveDate>()?).num_days()),
        "Invalid period"
    );
    let (day, game, ply): (String, String, i64) = match q.cursor {
        Some(c) => {
            ensure!(c.len() <= 512, "Invalid cursor");
            serde_json::from_str(&c)?
        }
        None => (q.end.to_string(), "~".into(), 1024),
    };
    let (index, predicate) = match (q.motif.is_some(), q.outcome.is_some()) {
        (true, true) => ("trend_both", "AND f.motif=?6 AND f.outcome=?7"),
        (true, false) => ("trend_motif", "AND f.motif=?6 AND ?7 IS NULL"),
        (false, true) => ("trend_outcome", "AND ?6 IS NULL AND f.outcome=?7"),
        (false, false) => ("trend_all", "AND ?6 IS NULL AND ?7 IS NULL"),
    };
    let mut rows=tx.prepare(&format!("SELECT f.game,f.ply,f.day,f.motif,f.outcome,f.played,f.solution,substr(g.white,1,128),substr(g.black,1,128)
        FROM trend_fact f INDEXED BY {index} CROSS JOIN games g ON g.id=f.game
        WHERE f.first=1 AND f.day BETWEEN ?1 AND ?2 AND (f.day,f.game,f.ply)<(?3,?4,?5) {predicate}
        ORDER BY f.day DESC,f.game DESC,f.ply DESC LIMIT 26"))?
        .query_map(params![q.start.to_string(),q.end.to_string(),day,game,ply,q.motif,q.outcome], |r| {
            Ok(Opportunity {
                game: r.get(0)?,
                ply: r.get(1)?,
                day: r.get(2)?,
                motif: r.get(3)?,
                outcome: r.get(4)?,
                played: r.get(5)?,
                solution: r.get(6)?,
                white: r.get(7)?,
                black: r.get(8)?,
            })
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
    let next = if rows.len() > 25 {
        rows.pop();
        let last = &rows[24];
        Some(serde_json::to_string(&(&last.day, &last.game, last.ply))?)
    } else {
        None
    };
    Ok(Opportunities { dataset: q.dataset, revision, items: rows, next })
}

#[derive(Debug)]
pub(crate) struct RevisionChanged;
impl std::fmt::Display for RevisionChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Tactical results changed. Refresh this page.")
    }
}
impl std::error::Error for RevisionChanged {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db, games};
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    fn chart(dataset: &str) -> Query {
        Query {
            dataset: dataset.to_owned(),
            start: Some("2026-09-01".parse().unwrap()),
            end: Some("2026-10-01".parse().unwrap()),
            range: None,
        }
    }
    #[test]
    fn dense_history_pages_fit_the_optional_json_limit() -> Result<()> {
        use std::time::{Duration, Instant};
        let files = tempfile::tempdir()?;
        let mut db = db::Database::init(&files.path().join("dense.sqlite"))?;
        let dataset = db::dataset(&db)?;
        // Populate more than the former page limit. Both the visible and
        // lookback days carry every motif and maximum-width integer counts.
        db.execute_batch("
            WITH RECURSIVE dates(day) AS (
                SELECT '2026-12-27' UNION ALL SELECT date(day,'-1 day') FROM dates WHERE day>'2016-01-01'
            )
            INSERT INTO trend_coverage SELECT day,9223372036854775807,9223372036854775807 FROM dates;
            WITH families(motif) AS (
                VALUES ('Mate'),('Fork'),('Pin'),('Skewer'),('Discovered attack'),('Discovered check'),
                       ('Winning exchange'),('Hanging piece'),('Unclassified')
            )
            INSERT INTO trend_daily SELECT day,motif,games,games,games FROM trend_coverage CROSS JOIN families;
        ")?;
        for (end, start) in [("2026-12-27", "2023-12-29"), ("2023-12-28", "2020-12-29")] {
            let page = browse(
                &mut db,
                Query {
                    dataset: dataset.clone(),
                    start: None,
                    end: Some(end.to_owned()),
                    range: Some("all".to_owned()),
                },
            )?;
            assert_eq!(page["start"], start);
            assert_eq!(page["end"], end);
            assert_eq!(page["coverage"].as_array().unwrap().len(), 1095 + 179);
            assert_eq!(page["days"].as_array().unwrap().len(), (1095 + 179) * 9);
            let bytes = crate::optional_read::encode(
                page,
                Instant::now() + Duration::from_secs(10),
                Default::default(),
            )?;
            assert!(bytes.len() <= 2 * 1024 * 1024);
        }
        Ok(())
    }

    #[test]
    fn late_mate_replaces_material_and_corrects_both_neighbors() -> Result<()> {
        let files = tempfile::tempdir()?;
        let mut db = db::Database::init(&files.path().join("review.sqlite"))?;
        let dataset = db::dataset(&db)?;
        let tx = db.transaction()?;
        games::test_puzzle_game(&tx, "a", Some("2026.09.10"))?;
        intake_date(&tx, "a", Some("2026-09-10".parse()?))?;
        scan(&tx, "a", false, true, [0, 2, 4, 6, 10].into_iter())?;
        scan(&tx, "a", true, true, std::iter::empty())?;
        for (ply, label, outcome) in [
            (4, "Queen fork", "found"),
            (2, "Knight fork", "missed"),
            (6, "Fork", "missed"),
            (10, "Fork", "equivalent"),
        ] {
            record(&tx, "a", ply, 2, "a2a3", Some((label, outcome, "b2b3")))?;
        }
        tx.commit()?;
        let partial = browse(&mut db, chart(&dataset))?;
        assert_eq!(partial["pending"], 1);
        assert_eq!(
            partial["days"][0],
            json!({"day":"2026-09-10","motif":"Fork","found":0,"missed":1,"equivalent":1})
        );
        let tx = db.transaction()?;
        record(
            &tx,
            "a",
            0,
            100,
            "a2a3",
            Some(("Mate in 2", "missed", "a2a4")),
        )?;
        record(
            &tx,
            "a",
            2,
            100,
            "a2a3",
            Some(("Mate in 1", "found", "a2a3")),
        )?;
        let before = tx.total_changes();
        record(
            &tx,
            "a",
            2,
            100,
            "a2a3",
            Some(("Mate in 1", "found", "a2a3")),
        )?;
        record(&tx, "a", 2, 2, "a2a3", None)?;
        assert_eq!(before, tx.total_changes());
        tx.commit()?;
        let result = browse(&mut db, chart(&dataset))?;
        assert_eq!(result["pending"], 0);
        assert_eq!(
            result["days"][0],
            json!({"day":"2026-09-10","motif":"Fork","found":1,"missed":0,"equivalent":1})
        );
        assert_eq!(
            result["days"][1],
            json!({"day":"2026-09-10","motif":"Mate","found":0,"missed":1,"equivalent":0})
        );
        let tx = db.transaction()?;
        intake_date(&tx, "a", Some("2026-09-22".parse()?))?;
        redate(&tx)?;
        tx.commit()?;
        let updated = browse(&mut db, chart(&dataset))?;
        assert_eq!(
            updated["coverage"],
            json!([{"day":"2026-09-22","games":1,"complete":1}])
        );
        assert_eq!(updated["days"][0]["day"], "2026-09-22");
        assert_eq!(updated["days"].as_array().unwrap().len(), 2);
        Ok(())
    }

    #[test]
    fn reads_only_projections_and_addresses_sequence_starts() -> Result<()> {
        let files = tempfile::tempdir()?;
        let path = files.path().join("trend.sqlite");
        let mut db = db::Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        let tx = db.transaction()?;
        games::test_puzzle_game(&tx, "one", Some("2026.09.02"))?;
        for ply in (0..104).step_by(4) {
            record(&tx, "one", ply, 2, "b2b3", Some(("Pin", "found", "b2b3")))?;
        }
        tx.commit()?;
        drop(db);
        let mut reader = db::Database::read(&path)?;
        reader.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read {
                table_name: "trend_repair" | "trend_pending",
                column_name: "",
            } => Authorization::Allow,
            AuthAction::Read {
                table_name,
                column_name,
                ..
            } if !matches!(
                table_name,
                "metadata" | "trend_head" | "trend_fact" | "trend_daily" | "trend_coverage"
            ) && !(table_name == "games"
                && matches!(column_name, "id" | "white" | "black")) =>
            {
                Authorization::Deny
            }
            AuthAction::Insert { .. } | AuthAction::Update { .. } | AuthAction::Delete { .. } => {
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }));
        assert!(reader.prepare("SELECT game FROM trend_repair").is_err());
        assert!(reader.prepare("SELECT outcome FROM trend_pending").is_err());
        let before = browse(&mut reader, chart(&dataset))?;
        assert_eq!(before["days"][0]["found"], 26);
        let rev = before["revision"].as_i64().unwrap();
        let page = |revision, cursor| Page {
            dataset: dataset.clone(),
            start: "2026-09-01".parse().unwrap(),
            end: "2026-09-30".parse().unwrap(),
            motif: Some("Pin".into()),
            outcome: Some("found".into()),
            cursor,
            revision,
        };
        let first = opportunities(&mut reader, page(rev, None))?;
        assert_eq!(first.items.len(), 25);
        let last = opportunities(
            &mut reader,
            page(rev, Some(first.next.unwrap())),
        )?;
        assert_eq!(last.items.len(), 1);
        assert_eq!(last.items[0].ply, 0);
        assert!(
            opportunities(&mut reader, page(rev + 1, None))
                .unwrap_err()
                .is::<RevisionChanged>()
        );
        // Controlled negative: inject a private Runner read at the actual projection.
        let mut poisoned = db::Database::open(&path)?;
        poisoned.execute_batch("CREATE TEMP VIEW trend_daily AS SELECT d.* FROM main.trend_daily d WHERE NOT EXISTS(SELECT 1 FROM jobs)")?;
        poisoned.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read {
                table_name: "jobs", ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let error = browse(&mut poisoned, chart(&dataset)).unwrap_err();
        assert!(
            error.to_string().contains("prohibited") || error.to_string().contains("authorized"),
            "{error:#}"
        );
        poisoned.execute_batch("DROP VIEW temp.trend_daily")?;
        assert_eq!(browse(&mut poisoned, chart(&dataset))?, before);
        Ok(())
    }
}

#[cfg(test)]
mod correction_tests {
    use super::*;
    #[test]
    fn never_publish_mixed_dates_or_complete_with_new_work() -> Result<()> {
        let files = tempfile::tempdir()?;
        let mut db = crate::db::Database::init(&files.path().join("redate.db"))?;
        let dataset = crate::db::dataset(&db)?;
        let query = || Query {
            dataset: dataset.clone(),
            start: Some("2026-09-01".into()),
            end: Some("2026-09-30".into()),
            range: None,
        };
        let tx = db.transaction()?;
        crate::games::test_puzzle_game(&tx, "a", Some("2026.09.01"))?;
        intake_date(&tx, "a", Some("2026-09-01".parse()?))?;
        scan(&tx, "a", true, true, std::iter::empty())?;
        scan(&tx, "a", false, true, (0..52).step_by(4))?;
        for ply in (0..52).step_by(4) {
            record_live(
                &tx,
                "a",
                ply,
                2,
                "d1d5",
                Some(Verdict {
                    motif: Motif::Pin,
                    outcome: Outcome::Found,
                    solution: "d1d5",
                }),
            )?;
        }
        tx.commit()?;
        assert_eq!(browse(&mut db, query())?["pending"], 0);
        let tx = db.transaction()?;
        scan(&tx, "a", false, true, [54].into_iter())?;
        tx.commit()?;
        assert_eq!(browse(&mut db, query())?["pending"], 1);
        let tx = db.transaction()?;
        intake_date(&tx, "a", Some("2026-09-15".parse()?))?;
        redate(&tx)?;
        tx.commit()?;
        assert!(
            browse(&mut db, query())
                .unwrap_err()
                .is::<crate::optional_read::Unavailable>()
        );
        let tx = db.transaction()?;
        record_live(&tx, "a", 54, 2, "d1d5", None)?;
        redate(&tx)?;
        tx.commit()?;
        let chart = browse(&mut db, query())?;
        assert_eq!(
            chart["coverage"],
            json!([{"day":"2026-09-15","games":1,"complete":1}])
        );
        assert_eq!(
            chart["days"],
            json!([{"day":"2026-09-15","motif":"Pin","found":13,"missed":0,"equivalent":0}])
        );
        Ok(())
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    #[test]
    fn integrity_transient_completion_is_not_permanent_loss() -> Result<()> {
        let files = tempfile::tempdir()?;
        let mut db = crate::db::Database::init(&files.path().join("end.db"))?;
        let tx = db.transaction()?;
        crate::games::test_puzzle_game(&tx, "a", Some("2026.09.01"))?;
        assert!(crate::game_pipeline::refresh_eligibility(&tx, "a", true)?.1);
        tx.execute_batch(
            "CREATE TEMP TRIGGER fail_end BEFORE UPDATE OF mates ON trend_game
                BEGIN SELECT RAISE(ABORT,'completion unavailable'); END;",
        )?;
        scan(&tx, "a", true, true, std::iter::empty())?;
        tx.commit()?;
        assert!(date_refresh_due(&db)?);
        db.execute_batch("DROP TRIGGER fail_end")?;
        let tx = db.transaction()?;
        redate(&tx)?;
        for _ in 0..2 {
            scan(&tx, "a", true, true, std::iter::empty())?;
            scan(&tx, "a", false, true, std::iter::empty())?;
        }
        tx.commit()?;
        assert!(!date_refresh_due(&db)?);
        assert!(db.prepare("SELECT 1 FROM trend_game WHERE mates AND material AND complete AND NOT failed")?.exists([])?);
        Ok(())
    }

    #[test]
    fn integrity_replays_scan_evidence() -> Result<()> {
        let files = tempfile::tempdir()?;
        let path = files.path().join("scan.db");
        let mut db = crate::db::Database::init(&path)?;
        let tx = db.transaction()?;
        crate::games::test_puzzle_game(&tx, "a", Some("2026.09.01"))?;
        assert!(crate::game_pipeline::refresh_eligibility(&tx, "a", true)?.1);
        tx.execute_batch(
            "CREATE TEMP TRIGGER fail_wait BEFORE INSERT ON trend_wait
                BEGIN SELECT RAISE(ABORT,'wait unavailable'); END;
             CREATE TEMP TRIGGER fail_end BEFORE UPDATE OF mates ON trend_game
                BEGIN SELECT RAISE(ABORT,'completion unavailable'); END;",
        )?;
        scan(&tx, "a", false, false, (0..80).step_by(2))?;
        scan(&tx, "a", false, true, [78, 80].into_iter())?;
        scan(&tx, "a", true, true, std::iter::empty())?;
        tx.commit()?;
        assert!(date_refresh_due(&db)?);
        drop(db);
        let mut db = crate::db::Database::init(&path)?;
        let tx = db.transaction()?;
        record_live(&tx, "a", 0, 2, "e1e8", None)?;
        redate(&tx)?;
        tx.commit()?;
        assert!(date_refresh_due(&db)?, "only one page may settle per turn");
        let tx = db.transaction()?;
        redate(&tx)?;
        tx.commit()?;
        assert!(!date_refresh_due(&db)?);
        assert_eq!(db.query_row("SELECT count(*) FROM trend_wait", [], |r| r.get::<_,i64>(0))?, 40);
        assert!(db.prepare("SELECT 1 FROM trend_game WHERE mates AND material AND NOT complete AND NOT failed")?.exists([])?);
        let tx = db.transaction()?;
        for ply in (2..=80).step_by(2) {
            record_live(&tx, "a", ply, 2, "e1e8", None)?;
        }
        for _ in 0..2 {
            scan(&tx, "a", true, true, std::iter::empty())?;
            scan(&tx, "a", false, true, std::iter::empty())?;
        }
        tx.commit()?;
        assert!(db.prepare("SELECT 1 FROM trend_coverage WHERE day='2026-09-01' AND games=1 AND complete=1")?.exists([])?);
        Ok(())
    }

    #[test]
    fn missing_initial_projection_is_fenced_until_repaired() -> Result<()> {
        verify_date_repair("BEFORE INSERT ON trend_game")?;
        verify_date_repair("BEFORE UPDATE ON trend_head")
    }

    fn verify_date_repair(fault: &str) -> Result<()> {
        use crate::{chess, game_pipeline, games};
        let files = tempfile::tempdir()?;
        let mut db = crate::db::Database::init(&files.path().join("fence.db"))?;
        let dataset = crate::db::dataset(&db)?;
        let query = || Query {
            dataset: dataset.clone(),
            start: Some("2026-09-01".into()),
            end: Some("2026-09-30".into()),
            range: None,
        };
        let tx = db.transaction()?;
        let day = Some("2026-09-01".parse()?);
        super::super::test_puzzle_game(&tx, "first", Some("2026.09.01"))?;
        intake_date(&tx, "first", day)?;
        scan(&tx, "first", true, true, std::iter::empty())?;
        scan(&tx, "first", false, true, std::iter::empty())?;
        tx.execute_batch(&format!(
            "CREATE TEMP TRIGGER fail_first {fault} BEGIN SELECT RAISE(ABORT,'unavailable'); END;"
        ))?;
        let text =
            "[White \"Learner\"]\n[Black \"Opponent\"]\n[Date \"2026.09.01\"]\n\n1. e4 e5 1/2-1/2";
        let candidate =
            games::archive_game(chess::parse_pgn(text, false, 1)?.remove(0)?, "Learner")?;
        let games::Acceptance::Added(id) = games::accept_game(&tx, &candidate)? else {
            anyhow::bail!("expected a new game")
        };
        game_pipeline::refresh_eligibility(&tx, &id, true)?;
        tx.commit()?;
        assert_eq!(
            db.query_row("SELECT count(*) FROM games", [], |r| r.get::<_, usize>(0))?,
            2
        );
        assert!(date_refresh_due(&db)?);
        assert!(
            browse(&mut db, query())
                .unwrap_err()
                .is::<crate::optional_read::Unavailable>()
        );
        let tx = db.transaction()?;
        assert!(redate(&tx).is_err());
        tx.rollback()?;
        db.execute_batch("DROP TRIGGER fail_first")?;
        let tx = db.transaction()?;
        redate(&tx)?;
        tx.commit()?;
        assert!(!date_refresh_due(&db)?);
        assert_eq!(
            browse(&mut db, query())?["coverage"],
            json!([{"day":"2026-09-01","games":2,"complete":1}])
        );
        Ok(())
    }

    #[test]
    fn accepted_mate_replays_before_reporting_resumes() -> Result<()> {
        verify_mate_repair("BEFORE INSERT ON trend_daily WHEN NEW.motif='Mate'")?;
        verify_mate_repair("BEFORE UPDATE ON trend_head")
    }

    fn verify_mate_repair(fault: &str) -> Result<()> {
        use crate::{chess, db, game_mates, games, scanner};
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::time::{Duration, Instant};
        let files = tempfile::tempdir()?;
        let path = files.path().join("verdict.db");
        let mut db = db::Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        let query = || Query {
            dataset: dataset.clone(),
            start: Some("2026-09-01".into()),
            end: Some("2026-09-30".into()),
            range: None,
        };
        let fen = "6k1/5ppp/8/8/8/8/8/R3R1K1 w - - 0 1";
        let board = chess::position(fen)?;
        let finding = scanner::MateFinding {
            ply: 0,
            position: chess::position_id(&board),
            fen: fen.into(),
            played: "e1e8".into(),
            proof: chess::mates::prove(&board, Instant::now() + Duration::from_secs(5))?.unwrap(),
            covered: false,
        };
        let tx = db.transaction()?;
        games::test_puzzle_game(&tx, "a", Some("2026.09.01"))?;
        intake_date(&tx, "a", Some("2026-09-01".parse()?))?;
        scan(&tx, "a", true, true, std::iter::empty())?;
        scan(&tx, "a", false, true, [0].into_iter())?;
        record_live(
            &tx,
            "a",
            0,
            2,
            &finding.played,
            Some(Verdict {
                motif: Motif::Fork,
                outcome: Outcome::Missed,
                solution: "a1a2",
            }),
        )?;
        let previous = basis(&tx, &dataset)?;
        tx.execute_batch(&format!(
            "CREATE TEMP TRIGGER reject_mate {fault} BEGIN SELECT RAISE(ABORT,'unavailable'); END;",
        ))?;
        assert_eq!(game_mates::publish_shared(&tx, "a", &finding)?, 1);
        tx.commit()?;
        assert!(
            db.prepare("SELECT 1 FROM game_mate_findings WHERE game_id='a' AND outcome='played'")?
                .exists([])?
        );
        assert!(
            db.prepare("SELECT 1 FROM trend_daily WHERE motif='Fork' AND missed=1")?
                .exists([])?
        );
        assert!(
            browse(&mut db, query())
                .unwrap_err()
                .is::<crate::optional_read::Unavailable>()
        );
        drop(db);
        let mut db = db::Database::open(&path)?;
        assert!(date_refresh_due(&db)?);
        let tx = db.transaction()?;
        assert_eq!(game_mates::publish_shared(&tx, "a", &finding)?, 0);
        tx.commit()?;
        assert!(
            !db.prepare("SELECT 1 FROM game_puzzle_collection")?
                .exists([])?
        );
        assert!(!db.prepare("SELECT 1 FROM cards")?.exists([])?);
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read { table_name, .. }
                if !table_name.starts_with("trend_")
                    && !matches!(table_name, "games" | "metadata") =>
            {
                Authorization::Deny
            }
            AuthAction::Insert { table_name }
            | AuthAction::Update { table_name, .. }
            | AuthAction::Delete { table_name }
                if !table_name.starts_with("trend_") =>
            {
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }));
        let tx = db.transaction()?;
        redate(&tx)?;
        tx.commit()?;
        assert!(!date_refresh_due(&db)?);
        let chart = browse(&mut db, query())?;
        assert_eq!(
            chart["days"],
            json!([{"day":"2026-09-01","motif":"Mate","found":1,"missed":0,"equivalent":0}])
        );
        assert_eq!(chart["pending"], 0);
        let stale = Page {
            dataset: dataset.clone(),
            revision: previous,
            start: "2026-09-01".into(),
            end: "2026-09-30".into(),
            motif: None,
            outcome: None,
            cursor: None,
        };
        assert!(
            opportunities(&mut db, stale)
                .unwrap_err()
                .is::<RevisionChanged>()
        );
        assert!(
            db.prepare(
                "SELECT 1 FROM trend_fact WHERE game='a' AND ply=0 AND revision=100
            AND played='e1e8' AND solution='e1e8' AND motif='Mate' AND outcome='found'"
            )?
            .exists([])?
        );
        let before = db.total_changes();
        let tx = db.transaction()?;
        redate(&tx)?;
        tx.commit()?;
        assert_eq!(db.total_changes(), before);
        Ok(())
    }

    #[test]
    fn failed_negative_coalesces_and_never_replaces_newer_results() -> Result<()> {
        let files = tempfile::tempdir()?;
        let mut db = crate::db::Database::init(&files.path().join("negative.db"))?;
        let tx = db.transaction()?;
        crate::games::test_puzzle_game(&tx, "a", Some("2026.09.01"))?;
        intake_date(&tx, "a", Some("2026-09-01".parse()?))?;
        scan(&tx, "a", true, true, std::iter::empty())?;
        scan(&tx, "a", false, true, [0, 2].into_iter())?;
        let miss = Some(Verdict {
            motif: Motif::Pin,
            outcome: Outcome::Missed,
            solution: "a1a2",
        });
        record_live(&tx, "a", 0, 1, "e1e8", miss)?;
        tx.execute_batch(
            "CREATE TEMP TRIGGER fail_fact BEFORE INSERT ON trend_fact
            BEGIN SELECT RAISE(ABORT,'unavailable'); END;",
        )?;
        record_live(&tx, "a", 0, 2, "e1e8", None)?;
        record_live(&tx, "a", 2, 1, "e1e8", miss)?;
        record_live(&tx, "a", 2, 2, "e1e8", None)?;
        let before = tx.total_changes();
        record_live(&tx, "a", 2, 1, "e1e8", miss)?;
        assert_eq!(before, tx.total_changes());
        tx.commit()?;
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM trend_pending WHERE revision=2 AND outcome=''",
                [],
                |r| r.get::<_, usize>(0)
            )?,
            2
        );
        let tx = db.transaction()?;
        assert!(redate(&tx).is_err());
        tx.rollback()?;
        assert!(date_refresh_due(&db)?);
        db.execute_batch("DROP TRIGGER fail_fact")?;
        let tx = db.transaction()?;
        record_live(
            &tx,
            "a",
            2,
            100,
            "e1e8",
            Some(Verdict {
                motif: Motif::Mate,
                outcome: Outcome::Found,
                solution: "e1e8",
            }),
        )?;
        redate(&tx)?;
        tx.commit()?;
        assert!(date_refresh_due(&db)?);
        let tx = db.transaction()?;
        redate(&tx)?;
        tx.commit()?;
        assert!(!date_refresh_due(&db)?);
        assert!(
            db.prepare("SELECT 1 FROM trend_game WHERE game='a' AND complete=1 AND failed=0")?
                .exists([])?
        );
        assert!(db.prepare("SELECT 1 FROM trend_fact WHERE game='a' AND ply=0 AND revision=2 AND first=0 AND outcome=''")?.exists([])?);
        assert!(db.prepare("SELECT 1 FROM trend_fact WHERE game='a' AND ply=2 AND revision=100 AND first=1 AND motif='Mate'")?.exists([])?);
        assert!(
            !db.prepare("SELECT 1 FROM trend_daily WHERE missed>0")?
                .exists([])?
        );
        Ok(())
    }
}
