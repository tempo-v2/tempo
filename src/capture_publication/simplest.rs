//! One scored material verdict per versioned game occurrence.
use super::{CollectionAdmission, PublicationPermit, StaleWork, Unavailable, exchange};
use crate::{
    catalog,
    chess::{self, PuzzleTheme, forks, line_tactics},
    db, game_mates, game_puzzles, game_tactic_feedback, games,
    scanner::SimpleFinding,
    tactic_qualification::{self, Decision, Evidence},
    tactic_worker_protocol::{Failure, FindingKind, Root, Score, ScoredPosition, Side, Work},
};
use anyhow::{Context, Result, ensure};
use games::trends::{Motif as Family, Outcome, Verdict};
use pgn_reader::shakmaty::{Chess, Color, Position};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Instant;

mod recheck;
#[cfg(test)]
mod trend_tests;
pub(crate) use recheck::{RECHECK_INSTALL, admit_rechecks, rechecks_pending, stage_recheck};

const DEPTH: u8 = crate::tactic_worker_protocol::FORK_COMPARISON_DEPTH;
const FRESH_TURNS: u8 = 8;

// The worker reads the occurrence identity and ordered legal moves from their
// own columns. Only motif candidates belong to this JSON value.
fn encode_candidates(_db: &Connection, finding: &SimpleFinding) -> Result<String> {
    #[cfg(test)]
    if db::Database::version(_db)? < db::TACTIC_STORAGE_SCHEMA {
        return Ok(serde_json::to_string(finding)?);
    }
    #[derive(serde::Serialize)]
    struct Payload<'a> {
        captures: &'a [String],
        forks: &'a [forks::ForkRoot],
        lines: &'a [line_tactics::Root],
        #[serde(skip_serializing_if = "Option::is_none")]
        exchange: Option<&'a crate::scanner::ExchangeCandidates>,
    }
    Ok(serde_json::to_string(&Payload {
        captures: &finding.captures,
        forks: &finding.forks,
        lines: &finding.lines,
        exchange: finding.exchange.as_ref(),
    })?)
}

pub(crate) fn record(
    tx: &Transaction<'_>,
    revision: i64,
    game: &str,
    finding: &SimpleFinding,
    archive: bool,
) -> Result<usize> {
    ensure!((1..recheck::RECHECK_SLOT).contains(&revision), "Invalid simple detector revision");
    if crate::capture_publication::eligibility::material_excluded(tx, game)? {
        return Ok(0);
    }
    Ok(tx.execute(
        "INSERT INTO simple_game_tactic_work(game_id,ply,revision,position_id,played,fen,candidates,legal,archive)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)
         ON CONFLICT(game_id,ply,revision) DO NOTHING",
        params![game, finding.ply, revision, finding.position, finding.played, finding.fen,
            encode_candidates(tx, finding)?, serde_json::to_string(&finding.legal)?, archive],
    )?)
}

// Reserved storage slot for collection work. Its detector version and policy
// are independent of this slot and of ordinary Games/Study detector revisions.
const COLLECTION_SLOT: i64 = i64::MAX;
const COLLECTION_POLICY: &str = "collection-material-v1";

pub(crate) struct CollectionIntake {
    pub changed: usize,
    pub searches: u64,
}

pub(crate) fn record_collection(
    tx: &Transaction<'_>,
    detector_revision: i64,
    game: &str,
    finding: &SimpleFinding,
    archive: bool,
    accepted_mate: bool,
) -> Result<CollectionIntake> {
    if crate::capture_publication::eligibility::material_excluded(tx, game)? {
        return Ok(CollectionIntake { changed: 0, searches: 0 });
    }
    // A predecessor fresh-review turn may already have offered this
    // occurrence before the frozen archive lane reached it.
    let adopted = tx.execute(
        "UPDATE simple_game_tactic_work SET archive=1
         WHERE game_id=?1 AND ply=?2 AND revision=?3 AND archive=0 AND outcome IS NULL AND ?4",
        params![game, finding.ply, COLLECTION_SLOT, archive],
    )?;
    if adopted != 0 {
        return Ok(CollectionIntake { changed: adopted, searches: 0 });
    }
    if accepted_mate || game_puzzles::has_occurrence(tx, game, finding.ply)? {
        return Ok(CollectionIntake { changed: 0, searches: 0 });
    }
    let already_recorded: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM simple_game_tactic_work WHERE game_id=?1 AND ply=?2 AND revision=?3)",
        params![game, finding.ply, COLLECTION_SLOT],
        |row| row.get(0),
    )?;
    if already_recorded {
        return Ok(CollectionIntake { changed: 0, searches: 0 });
    }
    let source: Option<(i64, bool, bool)> = tx.query_row(
        "SELECT id, outcome IS NOT NULL,
                outcome IS NOT 'retired' AND engine IS NOT NULL AND json_array_length(scores)=json_array_length(legal)
         FROM simple_game_tactic_work WHERE game_id=?1 AND ply=?2 AND revision=?3",
        params![game, finding.ply, detector_revision], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional()?;
    if let Some((id, settled, reusable)) = source {
        if reusable {
            return Ok(CollectionIntake { changed: reuse_shared_frame(tx, id, archive)?, searches: 0 });
        }
        // A compact verdict has already settled this detector occurrence.
        // Releasing its frame must not admit a second full search.
        if settled {
            return Ok(CollectionIntake { changed: 0, searches: 0 });
        }
    }
    let changed = tx.execute(
        "INSERT INTO simple_game_tactic_work(game_id,ply,revision,position_id,played,fen,candidates,legal,archive,review_saved,collection_detector_revision)
         VALUES (?1,?2,?8,?3,?4,?5,?6,?7,?10,1,?9) ON CONFLICT(game_id,ply,revision) DO NOTHING",
        params![game, finding.ply, finding.position, finding.played, finding.fen,
            encode_candidates(tx, finding)?, serde_json::to_string(&finding.legal)?, COLLECTION_SLOT, detector_revision, archive],
    )?;
    Ok(CollectionIntake { changed, searches: changed as u64 * finding.legal.len() as u64 })
}

/// Whether the archive still has a material verdict or shared score receipt to settle.
/// The indexed projection may be temporarily stale during a date correction.
/// A stale head is unavailable, never evidence of a qualification backlog.
fn pending_head(db: &Connection, sql: &str) -> Result<Option<bool>> {
    let game: Option<String> = db
        .query_row(&crate::capture_publication::eligibility::query(db, sql)?, [], |r| {
            r.get(0)
        })
        .optional()?;
    game.map(|game| crate::capture_publication::eligibility::material_excluded(db, &game).map(|excluded| !excluded))
        .transpose()
}

#[derive(Clone, Copy)]
enum PendingScope {
    Review,
    Archive,
    Collection,
}

/// Only ordinary qualification and collection receipts can hold up review
/// or archive completion. Exclude rechecks before any head or page limit.
fn status_source(_db: &Connection, index: &str) -> Result<String> {
    // Predecessor fixtures have neither analytics receipts nor status indexes.
    #[cfg(test)]
    if db::Database::version(_db)? < 119 {
        return Ok(format!("simple_game_tactic_work INDEXED BY simple_tactic_{index} WHERE"));
    }
    Ok(format!(
        "simple_game_tactic_work INDEXED BY simple_status_{index} WHERE revision<>{} AND",
        recheck::RECHECK_SLOT
    ))
}

/// During an eligible date correction the old flag can hide real work. Inspect
/// only addressed dirty eligible games and bounded unfinished-row pages. More
/// unexplored addresses mean the exact optional status is unavailable.
fn hidden_core_pending(db: &Connection, scope: PendingScope) -> Result<bool> {
    use crate::capture_publication::eligibility::{self as cutoff, STATUS_REPAIR_PAGE as PAGE};
    let games = cutoff::dirty_eligible(db, false)?;
    let mut incomplete = games.len() > PAGE;
    for (game, _) in games.iter().take(PAGE) {
        if cutoff::material_excluded(db, game)? {
            continue;
        }
        let mut query = db.prepare_cached(&format!(
            "SELECT archive,review_saved,collection_detector_revision IS NOT NULL
             FROM {} game_id=?1 AND cutoff_excluded=1 AND outcome IS NULL LIMIT ?2",
            status_source(db, "hidden_scope")?
        ))?;
        let rows = query
            .query_map(params![game, PAGE + 1], |r| {
                Ok((
                    r.get::<_, bool>(0)?,
                    r.get::<_, bool>(1)?,
                    r.get::<_, bool>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for &(archive, reviewed, collection) in rows.iter().take(PAGE) {
            let relevant = match scope {
                PendingScope::Review => !reviewed,
                PendingScope::Archive => archive,
                PendingScope::Collection => archive && collection,
            };
            if relevant {
                return Ok(true);
            }
        }
        incomplete |= rows.len() > PAGE;
    }
    ensure!(!incomplete, Unavailable);
    Ok(false)
}

fn hidden_reuse_pending(db: &Connection) -> Result<bool> {
    use crate::capture_publication::eligibility::{self as cutoff, STATUS_REPAIR_PAGE as PAGE};
    let games = cutoff::dirty_eligible(db, true)?;
    if games.is_empty() {
        return Ok(false);
    }
    let any:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM game_puzzle_reuse_pending INDEXED BY reuse_hidden_archive WHERE cutoff_excluded=1 AND archive=1)",[],|r|r.get(0))?;
    if !any {
        return Ok(false);
    }
    let mut incomplete = games.len() > PAGE;
    for (game, after_work) in games.iter().take(PAGE) {
        if cutoff::material_excluded(db, game)? {
            continue;
        }
        let mut query = db.prepare_cached(&format!(
            "SELECT id FROM {} game_id=?1 AND id>?2 ORDER BY id LIMIT ?3",
            status_source(db, "cutoff_game_work")?
        ))?;
        let work = query
            .query_map(params![game, after_work, PAGE + 1], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for id in work.iter().take(PAGE) {
            if db.query_row("SELECT EXISTS(SELECT 1 FROM game_puzzle_reuse_pending WHERE work=?1 AND cutoff_excluded=1 AND archive=1)",[id],|r|r.get::<_,bool>(0))? {return Ok(true);}
        }
        incomplete |= work.len() > PAGE;
    }
    ensure!(!incomplete, Unavailable);
    Ok(false)
}

fn pending_heads(db: &Connection, queries: &[(&str, &str)], scope: PendingScope) -> Result<bool> {
    let mut stale = false;
    for &(index, condition) in queries {
        let sql = format!(
            "SELECT game_id FROM {} cutoff_excluded=0 AND outcome IS NULL AND {condition} LIMIT 1",
            status_source(db, index)?
        );
        match pending_head(db, &sql)? {
            Some(true) => return Ok(true),
            Some(false) => stale = true,
            None => {}
        }
    }
    if hidden_core_pending(db, scope)? {
        return Ok(true);
    }
    ensure!(!stale, Unavailable);
    Ok(false)
}

pub(crate) fn archive_collection_pending(db: &Connection) -> Result<bool> {
    let simple=pending_head(db,"SELECT game_id FROM simple_game_tactic_work INDEXED BY simple_collection_archive_pending
        WHERE cutoff_excluded=0 AND collection_detector_revision IS NOT NULL AND archive=1 AND outcome IS NULL LIMIT 1")?;
    if simple == Some(true) {
        return Ok(true);
    }
    let work:Option<i64>=db.query_row(&crate::capture_publication::eligibility::query(db,"SELECT work FROM game_puzzle_reuse_pending INDEXED BY game_puzzle_reuse_ready WHERE cutoff_excluded=0 AND archive=1 LIMIT 1")?,[],|r|r.get(0)).optional()?;
    let mut stale = simple == Some(false);
    if let Some(work) = work {
        let game: String = db.query_row(
            "SELECT game_id FROM simple_game_tactic_work WHERE id=?1",
            [work],
            |r| r.get(0),
        )?;
        if !crate::capture_publication::eligibility::material_excluded(db, &game)? {
            return Ok(true);
        }
        stale = true;
    }
    if hidden_core_pending(db, PendingScope::Collection)? || hidden_reuse_pending(db)? {
        return Ok(true);
    }
    ensure!(!stale, Unavailable);
    Ok(false)
}

/// Resolve retained reuse requests from a complete score receipt, or let
/// that accepted collection request score its own roots independently.
pub(crate) fn advance_collection_reuse(
    tx: &Transaction<'_>,
    now: i64,
    collection: CollectionAdmission,
) -> Result<tempo_activity_wire::QueueAdmissions> {
    let mut admissions = tempo_activity_wire::QueueAdmissions::default();
    let origins: &[bool] = match collection {
        CollectionAdmission::RecentOnly => &[false],
        CollectionAdmission::RecentAndArchive => &[false, true],
    };
    for &archive in origins {
        let mut query = tx.prepare(
            &crate::capture_publication::eligibility::query(tx, "SELECT work FROM game_puzzle_reuse_pending
             WHERE cutoff_excluded=0 AND archive=?1 AND retry_at<=?2 ORDER BY retry_at,work LIMIT 2")?,
        )?;
        let work = query.query_map(params![archive, now], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for id in work {
            let game: String = tx.query_row("SELECT game_id FROM simple_game_tactic_work WHERE id=?1",[id],|r|r.get(0))?;
            if crate::capture_publication::eligibility::material_excluded(tx,&game)? { continue; }
            if reuse_shared_frame(tx, id, archive)? == 0 {
                let inserted = tx.execute(
                    "INSERT INTO simple_game_tactic_work(game_id,ply,revision,position_id,played,fen,candidates,legal,
                        archive,review_saved,collection_detector_revision)
                     SELECT game_id,ply,?3,position_id,played,fen,candidates,legal,?2,1,revision
                     FROM simple_game_tactic_work WHERE id=?1 AND collection_detector_revision IS NULL AND outcome IS NOT 'retired'
                     ON CONFLICT(game_id,ply,revision) DO NOTHING",
                    params![id, archive, COLLECTION_SLOT],
                )?;
                admissions.findings += inserted as u64;
            }
            tx.execute("DELETE FROM game_puzzle_reuse_pending WHERE work=?1", [id])?;
            release_reuse_payload(tx, id)?;
        }
    }
    Ok(admissions)
}

fn reuse_shared_frame(tx: &Transaction<'_>, id: i64, archive: bool) -> Result<usize> {
    Ok(tx.execute(
        "INSERT INTO simple_game_tactic_work(game_id,ply,revision,position_id,played,fen,candidates,legal,
             archive,review_saved,scores,engine,cursor,collection_detector_revision)
         SELECT game_id,ply,?3,position_id,played,fen,candidates,legal,?2,1,scores,engine,json_array_length(legal),revision
         FROM simple_game_tactic_work WHERE id=?1 AND collection_detector_revision IS NULL
             AND outcome IS NOT 'retired' AND engine IS NOT NULL
             AND json_array_length(scores)=json_array_length(legal)
         ON CONFLICT(game_id,ply,revision) DO NOTHING",
        params![id, archive, COLLECTION_SLOT],
    )?)
}

#[derive(Deserialize)]
struct Candidates {
    captures: Vec<String>,
    forks: Vec<forks::ForkRoot>,
    lines: Vec<line_tactics::Root>,
    #[serde(default)]
    exchange: Option<crate::scanner::ExchangeCandidates>,
}

struct Occurrence {
    work: Work,
    revision: i64,
    collection: bool,
    played: String,
    position: String,
    candidates: String,
    legal: Vec<String>,
    scores: String,
    engine: Option<String>,
    cursor: usize,
    generation: i64,
    exchange_step: usize,
    outcome: Option<String>,
    archive: bool,
    review_saved: bool,
}

fn occurrence(db: &Connection, id: i64) -> Result<Option<Occurrence>> {
    let dataset = db::dataset(db)?;
    let collection_revision = if db::Database::version(db)? >= db::GAME_PUZZLE_COLLECTION_SCHEMA {
        "collection_detector_revision"
    } else {
        "NULL"
    };
    let exchange_step = if db::Database::version(db)? >= db::GAME_MATERIAL_VERDICT_SCHEMA { "exchange_step" } else { "0" };
    let found = db
        .query_row(
            &format!("SELECT game_id,ply,revision,position_id,played,fen,candidates,legal,scores,engine,
                cursor,generation,outcome,archive,review_saved,{collection_revision},{exchange_step}
                FROM simple_game_tactic_work WHERE id=?1"),
            [id],
            |r| {
                let game: String = r.get(0)?;
                let ply: usize = r.get(1)?;
                let collection_revision: Option<i64> = r.get(15)?;
                let revision = collection_revision.unwrap_or(r.get::<_, i64>(2)?);
                let collection = collection_revision.is_some();
                let position: String = r.get(3)?;
                let played: String = r.get(4)?;
                let fen: String = r.get(5)?;
                let cursor = r.get(10)?;
                let generation = r.get(11)?;
                let exchange_step: usize = r.get(16)?;
                let token = chess::id(&[
                    &dataset,
                    if collection { COLLECTION_POLICY } else { "simple-material-v1" },
                    &game,
                    &ply.to_string(),
                    &revision.to_string(),
                    &position,
                    &played,
                    &fen,
                ]);
                Ok((
                    Work {
                        kind: FindingKind::Simple {
                            id,
                            cursor: cursor + exchange_step,
                            generation,
                        },
                        game,
                        ply,
                        token,
                        fen,
                        depth: DEPTH,
                    },
                    revision,
                    collection,
                    played,
                    position,
                    r.get(6)?,
                    r.get::<_, String>(7)?,
                    r.get(8)?,
                    r.get(9)?,
                    cursor,
                    generation,
                    exchange_step,
                    r.get(12)?,
                    r.get(13)?,
                    r.get(14)?,
                ))
            },
        )
        .optional()?;
    found
        .map(
            |(
                work,
                revision,
                collection,
                played,
                position,
                candidates,
                legal,
                scores,
                engine,
                cursor,
                generation,
                exchange_step,
                outcome,
                archive,
                review_saved,
            )| {
                Ok(Occurrence {
                    work,
                    revision,
                    collection,
                    played,
                    position,
                    candidates,
                    legal: decode_legal_roots(&legal)?,
                    scores,
                    engine,
                    cursor,
                    generation,
                    exchange_step,
                    outcome,
                    archive,
                    review_saved,
                })
            },
        )
        .transpose()
}

fn decode_legal_roots(saved: &str) -> serde_json::Result<Vec<String>> {
    serde_json::from_str(saved)
}

/// Roots and exchange work can each be known while the other is unreadable.
pub(super) fn observed_searches(
    legal: &str,
    cursor: usize,
    exchange_progress: Option<&str>,
) -> (u64, bool) {
    let roots = decode_legal_roots(legal)
        .map(|roots| roots.len().saturating_sub(cursor) as u64);
    let exchange = decode_exchange_progress(exchange_progress)
        .map(|progress| u64::from(progress.pending.is_some()));
    let unknown = roots.is_err() || exchange.is_err();
    (roots.unwrap_or(0) + exchange.unwrap_or(0), unknown)
}

pub(super) fn search_backlog(
    db: &Connection,
    now: i64,
    collection: CollectionAdmission,
    deadline: Instant,
) -> Result<tempo_activity_wire::EngineBacklog> {
    use tempo_activity_wire::EngineBacklog;
    let mut backlog = EngineBacklog::default();
    const STATUS_SAMPLE: usize = 256;
    'lanes: for (index, readiness) in [
        ("simple_tactic_review_ready", "review_saved=0 AND cursor=0"),
        ("simple_tactic_review_continuation", "review_saved=0 AND cursor>0"),
        ("simple_tactic_study_ready", "review_saved=1"),
    ] {
        for archive in [false, true] {
            if Instant::now() >= deadline {
                backlog.more = true;
                backlog.status_partial = true;
                break 'lanes;
            }
            let mut query = db.prepare_cached(&crate::capture_publication::eligibility::query(db, &format!(
                "SELECT legal,cursor,exchange_progress,
                        retry_at,collection_detector_revision IS NOT NULL
                 FROM simple_game_tactic_work INDEXED BY {index}
                 WHERE cutoff_excluded=0 AND outcome IS NULL AND archive=?1 AND {readiness} ORDER BY retry_at,id LIMIT ?2"
            ))?)?;
            let mut rows = query.query((archive, STATUS_SAMPLE + 1))?;
            for offset in 0..=STATUS_SAMPLE {
                let row = match rows.next() {
                    Ok(Some(row)) => row,
                    Ok(None) => break,
                    Err(error) if error.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted) => {
                        backlog.more = true;
                        backlog.status_partial = true;
                        return Ok(backlog);
                    }
                    Err(error) => return Err(error.into()),
                };
                if offset == STATUS_SAMPLE {
                    backlog.more = true;
                    backlog.status_partial = true;
                    break;
                }
                let legal: String = row.get(0)?;
                let exchange: Option<String> = row.get(2)?;
                let (count, unknown) = observed_searches(&legal, row.get(1)?, exchange.as_deref());
                if Instant::now() >= deadline {
                    backlog.more = true;
                    backlog.status_partial = true;
                    break 'lanes;
                }
                backlog.unknown_findings += u64::from(unknown);
                backlog.searches += count;
                if archive && row.get::<_, bool>(4)? && matches!(collection, CollectionAdmission::RecentOnly) {
                    backlog.paused += count;
                } else if row.get::<_, i64>(3)? > now {
                    backlog.delayed += count;
                }
            }
        }
    }
    Ok(backlog)
}

pub(super) fn offer(
    db: &Connection,
    now: i64,
    collection: CollectionAdmission,
) -> Result<Value> {
    if db::Database::version(db)? < db::SIMPLE_GAME_TACTICS_SCHEMA {
        return Ok(json!({"status":"ok", "work":null}));
    }
    let reviewed_first: bool = db.query_row(
        "SELECT reviewed_first FROM simple_tactic_phase WHERE singleton=1",
        [],
        |row| row.get(0),
    )?;
    let Some(id) = next_id(db, now, reviewed_first, collection)? else {
        return Ok(json!({"status":"ok", "work":null}));
    };
    let Some(found) = occurrence(db, id)? else {
        return Ok(json!({"status":"ok", "work":null}));
    };
    if let Some(root) = found.legal.get(found.cursor) {
        let mut reply = json!({"status":"ok", "work":found.work, "root":root});
        if found.current_material() {
            let candidates: Candidates = serde_json::from_str(&found.candidates)?;
            if let Some(exchange) = candidates.exchange {
                if exchange.roots.iter().any(|candidate| candidate.witness.first() == Some(root)) {
                    reply["exchange_variation"] = json!(true);
                }
                reply["history"] = serde_json::to_value(crate::tactic_worker_protocol::PositionHistory {
                    start: exchange.start,
                    moves: exchange.history,
                })?;
            }
        }
        return Ok(reply);
    }
    if found.current_material() && !found.collection
        && let Some(probe) = load_exchange_progress(db, id)?.pending
    {
        return Ok(json!({"status":"ok","work":found.work,"exchange_probe":probe}));
    }
    ensure!(
        found.cursor <= found.legal.len() + 2,
        "Invalid tactic score cursor"
    );
    Ok(json!({"status":"ok", "work":found.work, "evidence":{"status":"terminal"}}))
}

fn next_id(
    db: &Connection,
    now: i64,
    reviewed_first: bool,
    collection: CollectionAdmission,
) -> Result<Option<i64>> {
    let exclude_collection_archive = matches!(collection, CollectionAdmission::RecentOnly)
        && db::Database::version(db)? >= db::GAME_PUZZLE_COLLECTION_SCHEMA;
    for reviewed in [reviewed_first, !reviewed_first] {
        let (fresh_turns, deferred_archive) = db.query_row(
            "SELECT fresh_turns,deferred_archive FROM simple_tactic_scheduling WHERE review_saved=?1",
            [reviewed],
            |row| Ok((row.get::<_, u8>(0)?, row.get::<_, Option<bool>>(1)?)),
        )?;
        let archive_first = deferred_archive.map_or(fresh_turns >= FRESH_TURNS, |archive| !archive);
        let queries: &[&str] = if reviewed {
            &["SELECT id,game_id FROM simple_game_tactic_work INDEXED BY simple_tactic_study_ready
               WHERE cutoff_excluded=0 AND outcome IS NULL AND review_saved=1 AND archive=?1 AND retry_at<=?2
               ORDER BY retry_at,id LIMIT 1"]
        } else {
            &[
                "SELECT id,game_id FROM simple_game_tactic_work INDEXED BY simple_tactic_review_continuation
                 WHERE cutoff_excluded=0 AND outcome IS NULL AND review_saved=0 AND cursor>0 AND archive=?1 AND retry_at<=?2
                 ORDER BY retry_at,id LIMIT 1",
                "SELECT id,game_id FROM simple_game_tactic_work INDEXED BY simple_tactic_review_ready
                 WHERE cutoff_excluded=0 AND outcome IS NULL AND review_saved=0 AND cursor=0 AND archive=?1 AND retry_at<=?2
                 ORDER BY retry_at,id LIMIT 1",
            ]
        };
        for archive in [archive_first, !archive_first] {
            for sql in queries {
                let archive_unavailable = reviewed && archive && exclude_collection_archive;
                let head: Option<(i64,String)> = if archive_unavailable {
                    db.query_row(
                        &crate::capture_publication::eligibility::query(db, "SELECT id,game_id FROM simple_game_tactic_work INDEXED BY simple_tactic_study_unpaused_archive
                         WHERE cutoff_excluded=0 AND outcome IS NULL AND review_saved=1 AND archive=1 AND collection_detector_revision IS NULL AND retry_at<=?1
                         ORDER BY retry_at,id LIMIT 1")?,
                        [now], |row| Ok((row.get(0)?,row.get(1)?)),
                    ).optional()?
                } else {
                    db.query_row(&crate::capture_publication::eligibility::query(db, sql)?, params![archive, now], |row| Ok((row.get(0)?,row.get(1)?))).optional()?
                };
                if let Some((id,game))=head && !crate::capture_publication::eligibility::material_excluded(db,&game)? {
                    return Ok(Some(id));
                }
            }
        }
    }
    Ok(None)
}


fn addressed(db: &Connection, work: &Work) -> Result<(Occurrence, i64, usize)> {
    let FindingKind::Simple {
        id,
        cursor,
        generation,
    } = work.kind
    else {
        return Err(StaleWork.into());
    };
    if db::Database::version(db)? < db::SIMPLE_GAME_TACTICS_SCHEMA {
        return Err(StaleWork.into());
    }
    let found = occurrence(db, id)?.ok_or(StaleWork)?;
    // Retirement closes the next (unaccepted) turn. Earlier turns and the
    // restart that closed each older generation still have their receipts.
    ensure!(found.outcome.as_deref() != Some("retired") || work.kind != found.work.kind, StaleWork);
    let accepted_cursor =
        if generation == found.generation {
            Some(found.cursor + found.exchange_step)
        } else if generation < found.generation {
            db.query_row(
            "SELECT cursor FROM simple_tactic_previous_generation WHERE work=?1 AND generation=?2",
            params![id, generation], |r| r.get(0),
        ).optional()?
        } else {
            None
        };
    ensure!(
        work.token == found.work.token
            && work.game == found.work.game
            && work.ply == found.work.ply
            && work.fen == found.work.fen
            && work.depth == DEPTH
            && accepted_cursor.is_some_and(|accepted| cursor <= accepted),
        StaleWork
    );
    Ok((found, id, cursor))
}

pub(crate) fn retry(tx: &Transaction<'_>, work: &Work, error: Failure, now: i64) -> Result<()> {
    let (found, id, _) = addressed(tx, work)?;
    if found.outcome.is_none() && work.kind == found.work.kind {
        ensure!(!crate::capture_publication::eligibility::material_excluded(tx, &work.game)?, StaleWork);
        // Busy turns yield without counting against the engine failure backoff.
        let failed = !matches!(error, Failure::Busy | Failure::Cancelled);
        let postponed = tx.execute(
            "UPDATE simple_game_tactic_work SET failures=failures+?3,
                retry_at=?2+CASE WHEN ?3 THEN min(3600,60*(1<<min(failures,6))) ELSE 1 END
             WHERE id=?1 AND retry_at<=?2",
            params![id, now, failed],
        )?;
        if postponed == 1 {
            settle_turn(tx, &found, true)?;
        }
    }
    Ok(())
}

use crate::tactic_qualification::material::{self, CandidateView, Choice, Motif};

fn best_material(
    board: &Chess, candidates: &Candidates, lines: &[Root], played: &str,
    allow_found: bool, deadline: Instant,
) -> Result<Option<(Choice, i64, i64)>> {
    material::best_material(board, CandidateView {
        captures:&candidates.captures, forks:&candidates.forks, lines:&candidates.lines,
    }, lines, played, allow_found, deadline).map_err(|error| {
        if error.is::<material::ProofUnavailable>() { Unavailable.into() } else { error }
    })
}

pub(crate) enum Prepared {
    Replay(String),
    Score { scores: String, engine: String, variations: Option<String> },
    Restart,
    NeedPosition(String),
    Review(Review),
    SharedReview { review: Review, gain: Option<i16>, may_enroll: bool, motif: exchange::ReviewedMotif },
    SaveFollowups(String),
    Finish(Option<Lesson>),
    Collection(Option<CollectionLesson>),
    ExchangeCheckpoint { saved: String, queues_probe: bool },
    Shared(Option<SharedLesson>, bool),
}

#[derive(Default)]
pub(crate) struct Review {
    learner_mate: bool,
    opportunity: Option<Opportunity>,
    unresolved: bool,
    defer_alternative: bool,
    variations: Option<recheck::Variations>,
    missed: Option<Missed>,
    verified_fork: Option<forks::ForkRoot>,
    better_capture: Option<String>,
}

pub(super) fn family(motif: &Motif) -> Family {
    match motif {
        Motif::Capture => Family::HangingPiece,
        Motif::Fork(_) => Family::Fork,
        Motif::Line(line_tactics::Kind::Skewer) => Family::Skewer,
        Motif::Line(line_tactics::Kind::Pin) => Family::Pin,
        Motif::Line(line_tactics::Kind::DiscoveredAttack) => Family::DiscoveredAttack,
        Motif::Line(line_tactics::Kind::DiscoveredCheck) => Family::DiscoveredCheck,
    }
}

struct Opportunity {
    motif: Family,
    outcome: Outcome,
    solution: String,
}

impl Opportunity {
    /// Equally good play is only a conversion when it executed a proved root.
    fn classify(
        motif: Family, root: &str, played: &str, accepted: bool, missed: bool,
    ) -> Self {
        let found = root == played || accepted;
        Self {
            motif,
            outcome: if found { Outcome::Found } else if missed { Outcome::Missed } else { Outcome::Equivalent },
            solution: if found { played } else { root }.into(),
        }
    }
}

fn record_observation(tx: &Transaction<'_>, found: &Occurrence, review: &Review) -> Result<()> {
    if review.unresolved {
        return Ok(());
    }
    let revision = if found.recheck() { crate::scanner::SHARED_MATERIAL_VERSION } else { found.revision };
    games::trends::record_live(
        tx, &found.work.game, found.work.ply, revision, &found.played,
        review.opportunity.as_ref().map(|o| Verdict { motif: o.motif, outcome: o.outcome, solution: &o.solution }),
    )
}

struct Missed {
    motif: &'static str,
    moves: Vec<String>,
    played_cp: Option<i64>,
    chosen_cp: i64,
    best_cp: i64,
}

pub(crate) struct CollectionLesson {
    theme: PuzzleTheme,
    branches: Vec<crate::full_line::Branch>,
}

impl CollectionLesson {
    fn captures(theme: PuzzleTheme, answers: Vec<String>) -> Self {
        Self { theme, branches: answers.into_iter().map(|movement| crate::full_line::Branch {
            moves: vec![movement], endings: Vec::new(), checkmate_finish: false,
        }).collect() }
    }
}

pub(crate) struct SharedLesson {
    theme: PuzzleTheme,
    branches: Vec<crate::full_line::Branch>,
    demonstrations: Vec<game_tactic_feedback::Demonstration>,
    markup: Option<super::LessonFeedback>,
    evidence: Evidence,
}

fn decode_exchange_progress(saved: Option<&str>) -> serde_json::Result<exchange::Progress> {
    Ok(saved.map(serde_json::from_str).transpose()?.unwrap_or_default())
}

fn load_exchange_progress(db: &Connection, id: i64) -> Result<exchange::Progress> {
    let saved: Option<String> = db.query_row(
        "SELECT exchange_progress FROM simple_game_tactic_work WHERE id=?1",
        [id], |row| row.get(0),
    )?;
    Ok(decode_exchange_progress(saved.as_deref())?)
}

fn accept_exchange_probe(
    mut progress: exchange::Progress,
    evidence: &Evidence,
    followups: &[ScoredPosition],
    engine: Option<&str>,
    can_restart: bool,
) -> Result<Prepared> {
    let probe = progress.pending.take().context("Missing exchange probe")?;
    let invalid = || super::InvalidEvidence(anyhow::anyhow!("Invalid exchange follow-up"));
    let Evidence::Evaluated { depth: DEPTH, engine: scored, lines } = evidence else {
        return Err(invalid().into());
    };
    if engine != Some(scored.as_str()) {
        if can_restart {
            return Ok(Prepared::Restart);
        }
        return Ok(Prepared::Shared(None, false));
    }
    ensure!(lines.len() == 1 && probe.roots.contains(&lines[0].first_move), invalid());
    let board = chess::position(&probe.fen)?;
    tactic_qualification::validated_roots(&board, std::slice::from_ref(&lines[0].first_move), DEPTH, evidence)
        .map_err(super::InvalidEvidence)?;
    ensure!(followups.len() == 1 && followups[0].fen == probe.fen, invalid());
    let variation: Vec<String> = serde_json::from_value(followups[0].evidence.clone()).map_err(|_| invalid())?;
    ensure!(variation.len() <= chess::exchanges::MAX_PLIES + 2 && variation.first() == Some(&lines[0].first_move), invalid());
    let mut position = board;
    for movement in &variation {
        let movement = chess::parse_move(&position, movement).map_err(|_| invalid())?;
        position.play_unchecked(movement);
    }
    progress.checked.push(exchange::Checked { probe, root: lines[0].clone(), variation });
    Ok(Prepared::ExchangeCheckpoint { saved: serde_json::to_string(&progress)?, queues_probe: false })
}

pub(crate) enum Lesson {
    Capture {
        answers: Vec<String>,
        evidence: Evidence,
    },
    Line {
        exercise: crate::full_line::PublishedExercise,
        label: &'static str,
        feedback: super::LessonFeedback,
        evidence: Evidence,
    },
}

/// Save only legal, addressed engine variations for candidate exchange roots.
/// This evidence is a search witness. Continuation qualification still has to settle it.
fn prepare_exchange_variation(
    db: &Connection, found: &Occurrence, id: i64, board: &Chess, root: &str,
    followups: &[ScoredPosition],
) -> Result<Option<String>> {
    if followups.is_empty() {
        return Ok(None);
    }
    let candidates: Candidates = serde_json::from_str(&found.candidates)?;
    let invalid = || super::InvalidEvidence(anyhow::anyhow!("Invalid exchange root variation"));
    ensure!(found.current_material() && followups.len() == 1 && followups[0].fen == found.work.fen, invalid());
    ensure!(candidates.exchange.is_some_and(|exchange| exchange.roots.iter().any(|candidate|
        candidate.witness.first().is_some_and(|first| first == root)
    )), invalid());
    let variation: Vec<String> = serde_json::from_value(followups[0].evidence.clone()).map_err(|_| invalid())?;
    ensure!(variation.len() <= chess::exchanges::MAX_PLIES + 2
        && variation.first().is_some_and(|first| first == root), invalid());
    let mut position = board.clone();
    for movement in &variation {
        let parsed = chess::parse_move(&position, movement).map_err(|_| invalid())?;
        ensure!(chess::uci(parsed) == *movement, invalid());
        position.play_unchecked(parsed);
    }
    let stored: Option<String> = db.query_row(
        "SELECT exchange_variations FROM simple_game_tactic_work WHERE id=?1", [id], |row| row.get(0),
    )?;
    let mut variations: std::collections::BTreeMap<String, Vec<String>> = stored
        .as_deref().map(serde_json::from_str).transpose()?.unwrap_or_default();
    variations.insert(root.to_owned(), variation);
    let encoded = serde_json::to_string(&variations)?;
    ensure!(encoded.len() <= 32768, invalid());
    Ok(Some(encoded))
}

pub(crate) fn prepare(
    db: &Connection,
    work: &Work,
    evidence: &Evidence,
    followups: &[ScoredPosition],
    deadline: Instant,
) -> Result<Prepared> {
    let (found, id, _) = addressed(db, work)?;
    if work.kind != found.work.kind {
        return Ok(Prepared::Replay("kept".to_owned()));
    }
    if let Some(outcome) = found.outcome {
        return Ok(Prepared::Replay(outcome));
    }
    ensure!(!crate::capture_publication::eligibility::material_excluded(db, &work.game)?, StaleWork);
    let cursor = found.cursor;
    let rechecking = found.recheck();
    let shared = found.current_material() && !found.collection;
    let progress = if shared && cursor >= found.legal.len() {
        load_exchange_progress(db, id)?
    } else {
        exchange::Progress::default()
    };
    if progress.reviewed == Some(exchange::ReviewedMotif::ReviewOnly) {
        ensure!(matches!(evidence, Evidence::Terminal), "Unexpected finalization payload");
        return Ok(Prepared::Shared(None, false));
    }
    if progress.pending.is_some() {
        return accept_exchange_probe(
            progress, evidence, followups, found.engine.as_deref(),
            found.generation == 0,
        );
    }
    let board = super::checked_position(&work.fen, &found.position, &found.played)?;
    let mut scores: Vec<Root> = serde_json::from_str(&found.scores)?;
    ensure!(
        scores.len() == cursor.min(found.legal.len()),
        "Inconsistent tactic score coverage"
    );
    if let Some(root) = found.legal.get(cursor) {
        let variations = prepare_exchange_variation(db, &found, id, &board, root, followups)?;
        let line = tactic_qualification::validated_roots(
            &board,
            std::slice::from_ref(root),
            DEPTH,
            evidence,
        )
        .map_err(super::InvalidEvidence)?;
        let Evidence::Evaluated { engine, .. } = evidence else {
            unreachable!()
        };
        if found
            .engine
            .as_ref()
            .is_some_and(|previous| previous != engine)
        {
            return Ok(if shared && found.generation != 0 {
                Prepared::Shared(None, false)
            } else { Prepared::Restart });
        }
        scores.push(line[0].clone());
        return Ok(Prepared::Score {
            scores: serde_json::to_string(&scores)?,
            engine: engine.clone(),
            variations,
        });
    }
    ensure!(
        matches!(evidence, Evidence::Terminal),
        "Unexpected finalization payload"
    );
    let side = if board.turn() == Color::White {
        Side::White
    } else {
        Side::Black
    };
    scores.sort_unstable_by(|a, b| {
        b.score
            .order(side)
            .cmp(&a.score.order(side))
            .then_with(|| a.first_move.cmp(&b.first_move))
    });
    let frame = Evidence::Evaluated {
        depth: DEPTH,
        engine: found.engine.context("Missing score engine")?,
        lines: scores,
    };
    let lines = tactic_qualification::validated_roots(&board, &chess::legal(&board), DEPTH, &frame)
        .map_err(super::InvalidEvidence)?;
    let collection = found.collection;
    let accepted_mate = game_mates::has_accepted_mate(db, &work.game, work.ply)?
        || game_mates::has_material_mate(db, &work.game, work.ply, &work.fen, &found.played)?;
    let new_mate = !accepted_mate && (game_mates::scored_mate(&board, lines)
        || chess::mates::prove(&board, deadline).map_err(|_| Unavailable)?.is_some());
    let mate = accepted_mate || new_mate;
    let reviewing = !collection && !shared && cursor == found.legal.len();
    let empty = || {
        if shared || (collection && new_mate) {
            Prepared::Shared(None, new_mate)
        } else if collection {
            Prepared::Collection(None)
        } else if reviewing {
            Prepared::Review(Review { learner_mate: new_mate, ..Review::default() })
        } else {
            Prepared::Finish(None)
        }
    };
    if mate {
        return Ok(empty());
    }

    let candidates: Candidates = serde_json::from_str(&found.candidates)?;
    let chosen = best_material(&board, &candidates, lines, &found.played, collection || shared, deadline)?;
    let grouped_captures = if shared && chosen.as_ref().is_some_and(|(choice, _, _)|
        candidates.captures.contains(&choice.payoff.movements[0]))
    {
        tactic_qualification::same_piece_answers(&board, &candidates.captures, lines)?
            .map(|answers| super::safe_answers(&board, &answers, deadline).map(|safe| safe.then_some(answers)))
            .transpose()?.flatten()
    } else {
        None
    };
    let played = lines.iter().find(|root| root.first_move == found.played)
        .filter(|root| matches!(root.score, Score::Centipawns { .. }));
    let grouped_played = grouped_captures.as_ref().is_some_and(|answers| answers.contains(&found.played));
    let ordinary_miss = chosen.as_ref().filter(|(_, best, played_cp)|
        (played.is_none() || best - played_cp > tactic_qualification::EQUIVALENT_CP) && !grouped_played
    ).map(|(choice, best_cp, played_cp)| Missed {
        motif: choice.motif.label(),
        moves: choice.payoff.movements.clone(),
        played_cp: played.map(|_| *played_cp),
        chosen_cp: choice.cp,
        best_cp: *best_cp,
    });
    let mut review = if shared || reviewing {
        let mut review = if rechecking { Review::default() } else { review_marks(&board, &candidates, lines, &found.played)? };
        if let Some((choice, _, _)) = &chosen {
            let root = &choice.payoff.movements[0];
            let mut motif = family(&choice.motif);
            // Group membership proves the same gain even outside the near-best
            // window. Only a proof at the played root can change its family.
            if grouped_played && root != &found.played && !found.review_saved {
                motif = Family::HangingPiece;
                if rechecking {
                    if let Some((kind, _)) = material::capture_line(
                        &board, &candidates.lines, &found.played, deadline,
                    ).map_err(|_| Unavailable)? {
                        motif = family(&Motif::Line(kind));
                    }
                } else {
                    review.defer_alternative = candidates.lines.iter().any(|l| l.movement == found.played);
                }
            }
            review.opportunity = Some(Opportunity::classify(
                motif, root, &found.played, grouped_played, ordinary_miss.is_some(),
            ));
        }
        review.missed = ordinary_miss;
        Some(review)
    } else {
        None
    };
    let near_played = played.is_some_and(|root|
        lines[0].score.order(side).1 - root.score.order(side).1 <= tactic_qualification::EQUIVALENT_CP);
    let alternate_material = shared && !found.review_saved && near_played && (candidates.captures.contains(&found.played)
        || candidates.forks.iter().any(|f| f.movement == found.played)
        || candidates.lines.iter().any(|l| l.movement == found.played))
        && review.as_ref().and_then(|r| r.opportunity.as_ref())
            .is_some_and(|o| o.outcome == Outcome::Equivalent);
    if alternate_material && rechecking {
        let actual = material::played_material(&board, CandidateView {
            captures: &candidates.captures, forks: &candidates.forks, lines: &candidates.lines,
        }, lines, &found.played, deadline).map_err(|error| {
            if error.is::<material::ProofUnavailable>() { anyhow::Error::new(Unavailable) } else { error }
        })?;
        if let Some(actual) = actual && let Some(review) = &mut review {
            review.opportunity = Some(Opportunity::classify(
                family(&actual), &found.played, &found.played, true, false,
            ));
        }
    } else if alternate_material && let Some(review) = &mut review {
        // The Games verdict is ready. Proving another root belongs to a separate
        // receipt and never postpones acceptance of that verdict.
        review.defer_alternative = true;
    }
    let safe_capture = chosen.as_ref().is_some_and(|(choice, _, _)|
        choice.payoff.forced_plies == 1 && candidates.captures.contains(&choice.payoff.movements[0])
    );
    // A preferred immediate win suppresses exchange lesson construction.
    // It does not disprove a different exchange actually played in the game.
    if shared && safe_capture && !found.review_saved && near_played
        && let Some(exchange) = &candidates.exchange
        && exchange.roots.iter().any(|candidate| candidate.gain > 0
            && candidate.witness.first() == Some(&found.played))
        && let Some(review) = &mut review
        && review.opportunity.as_ref().is_some_and(|o| o.outcome == Outcome::Equivalent)
    {
        if rechecking {
            let saved: Option<String> = db.query_row(
                "SELECT exchange_variations FROM simple_game_tactic_work WHERE id=?1", [id], |row| row.get(0),
            )?;
            let variations = recheck::variations(&board, saved.as_deref(), &found.played)?;
            match exchange::played_exchange(&board, exchange, &found.played, &variations, &progress.checked, deadline)? {
                exchange::QualifiedDemo::Probe(probe) => {
                    let mut progress = progress;
                    progress.pending = Some(probe);
                    return Ok(Prepared::ExchangeCheckpoint {
                        saved: serde_json::to_string(&progress)?, queues_probe: true,
                    });
                }
                exchange::QualifiedDemo::Verified(_) => {
                    review.opportunity = Some(Opportunity::classify(
                        Family::WinningExchange, &found.played, &found.played, true, false,
                    ));
                }
                exchange::QualifiedDemo::Unresolved => review.unresolved = true,
            }
        } else {
            review.defer_alternative = true;
            // The primary capture already qualifies. A missing optional
            // variation may only delay the separate played-root check.
            let saved = db.query_row(
                "SELECT exchange_variations FROM simple_game_tactic_work WHERE id=?1",
                [id], |row| row.get::<_, Option<String>>(0),
            ).ok().flatten();
            let variations = recheck::variations(&board, saved.as_deref(), &found.played).unwrap_or_default();
            review.variations = Some(recheck::Variations::prepared(work, lines, &variations, Some(&found.played))?);
        }
    }
    let check_exchange = match progress.reviewed {
        Some(exchange::ReviewedMotif::Exchange) => true,
        Some(exchange::ReviewedMotif::Ordinary | exchange::ReviewedMotif::ReviewOnly) => false,
        None => !safe_capture,
    };
    if shared && check_exchange && let Some(candidates) = &candidates.exchange {
        let saved: Option<String> = db.query_row(
            "SELECT exchange_variations FROM simple_game_tactic_work WHERE id=?1", [id], |row| row.get(0),
        )?;
        let variations = recheck::variations(&board, saved.as_deref(), &found.played)?;
        let played_exchange = near_played && candidates.roots.iter().any(|candidate|
            candidate.gain > 0 && candidate.witness.first() == Some(&found.played));
        let conclusion = exchange::conclude(&board, candidates, lines, &variations, &progress.checked, found.review_saved, deadline)?;
        if !rechecking && !found.review_saved && (played_exchange || alternate_material)
            && !matches!(conclusion, exchange::Conclusion::Probe(_))
            && let Some(review) = &mut review
        {
            review.variations = Some(recheck::Variations::prepared(
                work, lines, &variations, played_exchange.then_some(found.played.as_str()),
            )?);
        }
        match conclusion {
            exchange::Conclusion::Inapplicable | exchange::Conclusion::Unresolved if found.review_saved =>
                return Ok(empty()),
            exchange::Conclusion::Inapplicable | exchange::Conclusion::Unresolved if chosen.is_none() && !candidates.complete => {
                if let Some(review) = &mut review { review.unresolved = true; }
            }
            exchange::Conclusion::Inapplicable => {}
            exchange::Conclusion::Unresolved => {
                // A different verified fork or line cannot resolve whether
                // the learner converted an equally good exchange.
                if let Some(review) = &mut review {
                    let unproved_play = played_exchange
                        && review.opportunity.as_ref().is_some_and(|o| o.outcome == Outcome::Equivalent);
                    review.unresolved = chosen.is_none() || unproved_play;
                    if !rechecking && unproved_play && !variations.contains_key(&found.played) {
                        review.defer_alternative = true;
                    }
                }
            }
            exchange::Conclusion::Probe(probe) => {
                let mut progress = progress;
                progress.pending = Some(probe);
                return Ok(Prepared::ExchangeCheckpoint { saved: serde_json::to_string(&progress)?, queues_probe: true });
            }
            exchange::Conclusion::Review { demonstration, may_enroll } => {
                let score = |root: &Root| matches!(root.score, Score::Centipawns { .. }).then(|| root.score.order(side).1);
                let best = score(&lines[0]).context("Missing best root score")?;
                let chosen = lines.iter().find(|root| root.first_move == demonstration.moves[0])
                    .and_then(score).context("Missing exchange root score")?;
                let played = lines.iter().find(|root| root.first_move == found.played).and_then(score);
                let is_miss = !played.is_some_and(|played| best - played <= tactic_qualification::EQUIVALENT_CP);
                let check_alternate = played_exchange && demonstration.moves[0] != found.played;
                let ordinary_found = review.as_ref().and_then(|r| r.opportunity.as_ref())
                    .is_some_and(|o| o.outcome == Outcome::Found);
                let defer_alternative = !ordinary_found && !rechecking && demonstration.moves[0] != found.played
                    && (check_alternate || alternate_material);
                let mut unresolved = false;
                let alternate = if check_alternate && !ordinary_found && rechecking {
                    match exchange::played_exchange(
                        &board, candidates, &found.played, &variations, &progress.checked, deadline,
                    )? {
                        exchange::QualifiedDemo::Probe(probe) => {
                            let mut progress = progress;
                            progress.pending = Some(probe);
                            return Ok(Prepared::ExchangeCheckpoint {
                                saved: serde_json::to_string(&progress)?, queues_probe: true,
                            });
                        }
                        exchange::QualifiedDemo::Verified(_) => true,
                        exchange::QualifiedDemo::Unresolved => { unresolved = true; false }
                    }
                } else { false };
                let opportunity = if ordinary_found && demonstration.moves[0] != found.played {
                    review.as_mut().and_then(|prior| prior.opportunity.take())
                } else {
                    Some(Opportunity::classify(
                        Family::WinningExchange, &demonstration.moves[0], &found.played, alternate, is_miss,
                    ))
                };
                let missed = is_miss.then_some(Missed {
                        motif: "Winning exchange", moves: demonstration.moves,
                        played_cp: played, chosen_cp: chosen, best_cp: best,
                    });
                return Ok(Prepared::SharedReview {
                    gain: missed.as_ref().map(|_| demonstration.gain),
                    review: Review { missed, opportunity, unresolved, defer_alternative, ..review.unwrap_or_default() },
                    may_enroll,
                    motif: exchange::ReviewedMotif::Exchange,
                });
            }
            exchange::Conclusion::Ready(branches, demonstrations) => {
                return Ok(Prepared::Shared(Some(SharedLesson {
                    theme: PuzzleTheme::WinningExchange, branches, demonstrations, markup: None, evidence: frame,
                }), false));
            }
        }
    }
    if shared && !found.review_saved {
        return Ok(Prepared::SharedReview {
            review: review.unwrap_or_default(),
            gain: None,
            may_enroll: chosen.is_some(),
            motif: exchange::ReviewedMotif::Ordinary,
        });
    }
    let publishable = |lesson: CollectionLesson, markup| {
        if shared {
            Prepared::Shared(Some(SharedLesson {
                theme: lesson.theme, branches: lesson.branches, demonstrations: vec![], markup, evidence: frame.clone(),
            }), false)
        } else {
            Prepared::Collection(Some(lesson))
        }
    };
    if reviewing {
        return Ok(Prepared::Review(review.unwrap_or_default()));
    }
    let Some((choice, _, _)) = chosen else {
        return Ok(empty());
    };
    let movement = &choice.payoff.movements[0];
    if candidates.captures.contains(movement) {
        if collection || shared {
            let answers = if shared {
                grouped_captures
            } else {
                tactic_qualification::same_piece_answers(&board, &candidates.captures, lines)?
                    .map(|answers| super::safe_answers(&board, &answers, deadline).map(|safe| safe.then_some(answers)))
                    .transpose()?.flatten()
            };
            if let Some(answers) = answers {
                return Ok(publishable(CollectionLesson::captures(choice.motif.collection_theme(), answers), None));
            }
            if matches!(choice.motif, Motif::Capture) {
                let accepted = tactic_qualification::leads_by_clear_margin(lines, movement)
                    && super::safe_answers(&board, &[movement.clone()], deadline)?;
                return Ok(if accepted {
                    publishable(CollectionLesson::captures(choice.motif.collection_theme(), vec![movement.clone()]), None)
                } else { empty() });
            }
        } else {
        let (decision, grouped) = tactic_qualification::qualify_capture_at_depth(
            &board,
            &candidates.captures,
            &found.played,
            &frame,
            DEPTH,
        )?;
        if let Some(answers) = grouped {
            return Ok(Prepared::Finish(
                super::safe_answers(&board, &answers, deadline)?
                    .then_some(Lesson::Capture { answers, evidence: frame }),
            ));
        }
        if matches!(choice.motif, Motif::Capture) {
            return Ok(Prepared::Finish(
                (decision == Decision::Unique(movement)).then(|| Lesson::Capture {
                    answers: vec![movement.clone()],
                    evidence: frame,
                }),
            ));
        }
        }
    }
    if !tactic_qualification::leads_by_clear_margin(lines, movement) {
        return Ok(empty());
    }
    ensure!(
        followups.len() <= crate::tactic_worker_protocol::TACTIC_FOLLOWUP_LIMIT,
        super::InvalidEvidence(anyhow::anyhow!("Too many tactic follow-ups"))
    );
    let saved_followups = cursor == found.legal.len() + if collection || shared { 1 } else { 2 };
    let persisted: Vec<ScoredPosition>;
    let followups = if saved_followups {
        ensure!(
            followups.is_empty(),
            super::InvalidEvidence(anyhow::anyhow!("Saved proof changed"))
        );
        let encoded: String = db.query_row(
            "SELECT followups FROM simple_game_tactic_work WHERE id=?1",
            [id],
            |r| r.get(0),
        )?;
        persisted = serde_json::from_str(&encoded)?;
        persisted.as_slice()
    } else {
        followups
    };
    if shared && matches!(&choice.motif, Motif::Fork(_)) {
        let Evidence::Evaluated { engine, .. } = &frame else { unreachable!() };
        for followup in followups {
            let reply: Evidence = serde_json::from_value(followup.evidence.clone()).map_err(|error| super::InvalidEvidence(error.into()))?;
            if let Evidence::Evaluated { engine: other, .. } = reply
                && &other != engine
            {
                return Ok(if found.generation == 0 { Prepared::Restart } else { empty() });
            }
        }
    }
    let theme = choice.motif.collection_theme();
    let (payoff, feedback, label) = match choice.motif {
        Motif::Fork(root) => {
            let targets = forks::verified_targets(&board, &root)?;
            let payoff = match super::scored_fork(&board, &root, followups, deadline)? {
                super::ScoredFork::Need(fen) => return Ok(Prepared::NeedPosition(fen)),
                super::ScoredFork::Unproved => return Ok(empty()),
                super::ScoredFork::Proved(payoff) => payoff,
            };
            if !saved_followups && !followups.is_empty() {
                return Ok(Prepared::SaveFollowups(serde_json::to_string(followups)?));
            }
            (
                payoff,
                super::LessonFeedback::ForkTargets(targets),
                root.piece.label(),
            )
        }
        Motif::Line(kind) => (
            choice.payoff,
            super::LessonFeedback::Arrows(choice.arrows),
            kind.label(),
        ),
        Motif::Capture => unreachable!("Capture uses the capture answer contract"),
    };
    let card = chess::id(&["game-puzzle-v1", &work.game, &work.ply.to_string()]);
    if !super::safe_material_route(&board, &payoff.movements, &payoff.endings, deadline)? {
        return Ok(empty());
    }
    if collection || shared {
        return Ok(publishable(CollectionLesson {
            theme,
            branches: vec![crate::full_line::Branch {
                moves: payoff.movements, endings: payoff.endings, checkmate_finish: false,
            }],
        }, Some(feedback)));
    }
    let moves = serde_json::to_string(&(&payoff.movements, &payoff.endings))?;
    let version = chess::id(&["simple-game-tactic-v1", &work.token, &moves, label]);
    let exercise = super::material_exercise(&card, &board, payoff, &version)?;
    Ok(Prepared::Finish(Some(Lesson::Line {
        exercise,
        label,
        feedback,
        evidence: frame,
    })))
}

// The replay address includes cursor + exchange_step and generation. Retain
// both counters, earlier generation boundaries and the original token inputs.
const COMPACT_RECEIPT: &str = "UPDATE simple_game_tactic_work SET
    outcome=coalesce(?2,outcome), candidates='{}', legal='[]', scores='[]',
    engine=NULL, followups=NULL, exchange_progress=NULL, exchange_variations=NULL
    WHERE id=?1 AND ((?2 IS NOT NULL AND outcome IS NULL) OR (?2 IS NULL AND outcome IS NOT NULL))";

/// After an accepted reuse request is fulfilled or retired, only a finished
/// source can release its frame. An in-progress source still needs its inputs.
pub(crate) fn release_reuse_payload(tx: &Transaction<'_>, id: i64) -> Result<()> {
    #[cfg(test)]
    if db::Database::version(tx)? < db::TACTIC_STORAGE_SCHEMA {
        return Ok(());
    }
    tx.execute(COMPACT_RECEIPT, params![id, Option::<&str>::None])?;
    Ok(())
}

fn settle_receipt(tx: &Transaction<'_>, id: i64, found: &Occurrence, outcome: &str) -> Result<()> {
    // Only predecessor ordinary work shared a frame with a separate, durable
    // collection request. Current work must never wait for optional collection.
    #[cfg(test)]
    if db::Database::version(tx)? < db::TACTIC_STORAGE_SCHEMA {
        tx.execute("UPDATE simple_game_tactic_work SET outcome=?2 WHERE id=?1", (id, outcome))?;
        return Ok(());
    }
    if found.collection || found.revision != 1 {
        ensure!(tx.execute(COMPACT_RECEIPT, (id, outcome))? == 1, StaleWork);
        return Ok(());
    }

    ensure!(tx.execute(
        "UPDATE simple_game_tactic_work SET outcome=?2 WHERE id=?1 AND outcome IS NULL",
        (id, outcome),
    )? == 1, StaleWork);
    // A failed reuse check must leave the frame intact without undoing the
    // accepted verdict. No new collection requests can be created for v1.
    tx.execute_batch("SAVEPOINT release_material_frame")?;
    let release = || -> Result<()> {
        let pending: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM game_puzzle_reuse_pending WHERE work=?1)",
            [id], |row| row.get(0),
        )?;
        if !pending {
            release_reuse_payload(tx, id)?;
        }
        Ok(())
    };
    if let Err(error) = release() {
        tx.execute_batch("ROLLBACK TO release_material_frame; RELEASE release_material_frame")?;
        eprintln!("Retained predecessor tactic frame after unavailable reuse check: {error:#}");
    } else {
        tx.execute_batch("RELEASE release_material_frame")?;
    }
    Ok(())
}

pub(crate) fn apply(
    tx: &Transaction<'_>,
    work: &Work,
    prepared: &Prepared,
    permit: PublicationPermit,
    now: i64,
) -> Result<(String, tempo_activity_wire::QueueAdmissions)> {
    let mut admissions = tempo_activity_wire::QueueAdmissions::default();
    let (found, id, _) = addressed(tx, work)?;
    if work.kind != found.work.kind {
        return Ok(("kept".to_owned(), admissions));
    }
    if let Some(outcome) = &found.outcome {
        return Ok((outcome.clone(), admissions));
    }
    ensure!(!crate::capture_publication::eligibility::material_excluded(tx, &work.game)?, StaleWork);
    let outcome = match prepared {
        Prepared::Score { engine, scores, variations } => {
            tx.execute(
                "UPDATE simple_game_tactic_work SET cursor=cursor+1,scores=?2,engine=?3,
                 failures=0,retry_at=?4,exchange_variations=coalesce(?5,exchange_variations) WHERE id=?1",
                params![id, scores, engine, now, variations],
            )?;
            "kept"
        }
        Prepared::Restart => {
            admissions.searches = found.legal.len() as u64;
            tx.execute(
                "INSERT INTO simple_tactic_previous_generation(work,generation,cursor) VALUES(?1,?2,?3)",
                params![id, found.generation, found.cursor + found.exchange_step],
            )?;
            let progress = if found.current_material() && found.review_saved {
                let reviewed = load_exchange_progress(tx, id)?.reviewed;
                Some(serde_json::to_string(&exchange::Progress { reviewed, ..Default::default() })?)
            } else {
                None
            };
            tx.execute(
                "UPDATE simple_game_tactic_work SET cursor=0,generation=generation+1,scores='[]',
                 engine=NULL,followups=NULL,exchange_variations=NULL,exchange_progress=?3,exchange_step=0,
                 failures=0,retry_at=?2 WHERE id=?1",
                params![id, now + 1, progress],
            )?;
            "kept"
        }
        Prepared::Review(review) => {
            ensure!(!found.recheck(), StaleWork);
            if review.learner_mate {
                if catalog::active_game_material(tx, &work.game, work.ply)? {
                    permit.require()?;
                }
                game_mates::accept_material_mate(tx, &work.game, work.ply, &work.fen, &found.played)?;
                crate::game_tactic_publication::withdraw_material(tx, &work.game, work.ply)?;
            }
            if found.revision > games::missed_tactics::material_verdict_revision(tx, &work.game, work.ply)? {
                save_review(tx, &found, review)?;
                games::missed_tactics::accept_material_verdict(tx, &work.game, work.ply, found.revision)?;
            }
            tx.execute(
                "UPDATE simple_game_tactic_work SET cursor=cursor+1,review_saved=1,failures=0,retry_at=?2 WHERE id=?1",
                params![id, now],
            )?;
            "kept"
        }
        Prepared::SharedReview { review, gain, may_enroll, motif } => {
            let eligible = !game_mates::has_accepted_mate(tx, &work.game, work.ply)?
                && !game_mates::has_material_mate(tx, &work.game, work.ply, &work.fen, &found.played)?;
            if eligible && review.defer_alternative {
                admissions.searches = recheck::defer_alternative(tx, id, work, review.variations.as_ref())?;
            } else if eligible {
                record_observation(tx, &found, review)?;
            } else {
                record_observation(tx, &found, &Review::default())?;
            }
            if found.recheck() {
                settle_receipt(tx, id, &found, "kept")?;
                settle_turn(tx, &found, false)?;
                return Ok(("kept".to_owned(), admissions));
            }
            if eligible && found.revision > games::missed_tactics::material_verdict_revision(tx, &work.game, work.ply)? {
                save_review(tx, &found, review)?;
                if let Some(gain) = gain {
                    games::missed_tactics::save_material_gain(tx, &work.game, work.ply, *gain)?;
                }
                games::missed_tactics::accept_material_verdict(tx, &work.game, work.ply, found.revision)?;
            }
            if eligible {
                let mut progress = load_exchange_progress(tx, id)?;
                progress.reviewed = Some(if *may_enroll { *motif } else { exchange::ReviewedMotif::ReviewOnly });
                tx.execute(
                    "UPDATE simple_game_tactic_work SET review_saved=1,exchange_step=exchange_step+1,
                     retry_at=?2,exchange_progress=?3 WHERE id=?1",
                    params![id, now, serde_json::to_string(&progress)?],
                )?;
            } else {
                settle_receipt(tx, id, &found, "kept")?;
            }
            "kept"
        }
        Prepared::SaveFollowups(frames) => {
            tx.execute(
                "UPDATE simple_game_tactic_work SET cursor=cursor+1,followups=?2,
                    failures=0,retry_at=?3 WHERE id=?1",
                params![id, frames, now],
            )?;
            "kept"
        }
        Prepared::Finish(lesson) => {
            ensure!(!found.recheck(), StaleWork);
            let outcome = if found.revision > catalog::material_verdict_revision(tx, &work.game, work.ply)? {
                let outcome = finish(tx, &found, lesson.as_ref(), permit)?;
                catalog::accept_material_verdict(tx, &work.game, work.ply, found.revision)?;
                outcome
            } else {
                if game_mates::has_material_mate(tx, &work.game, work.ply, &work.fen, &found.played)?
                    && !game_mates::has_accepted_mate(tx, &work.game, work.ply)?
                    && catalog::active_game_material(tx, &work.game, work.ply)?
                {
                    permit.require()?;
                    catalog::withdraw_game_material_at(tx, &work.game, work.ply)?;
                }
                "kept"
            };
            settle_receipt(tx, id, &found, outcome)?;
            outcome
        }
        Prepared::ExchangeCheckpoint { saved, queues_probe } => {
            admissions.searches = u64::from(*queues_probe);
            tx.execute(
                "UPDATE simple_game_tactic_work SET exchange_progress=?2,exchange_step=exchange_step+1,
                 failures=0,retry_at=?3 WHERE id=?1",
                params![id, saved, now],
            )?;
            "kept"
        }
        Prepared::Shared(lesson, mate) => {
            if !found.collection && (*mate || game_mates::has_accepted_mate(tx, &work.game, work.ply)?
                || game_mates::has_material_mate(tx, &work.game, work.ply, &work.fen, &found.played)?) {
                record_observation(tx, &found, &Review::default())?;
            }
            let outcome = if found.recheck() {
                "kept"
            } else {
                finish_shared(tx, &found, lesson.as_ref(), *mate, permit)?
            };
            settle_receipt(tx, id, &found, outcome)?;
            outcome
        }
        Prepared::Collection(lesson) => {
            ensure!(!found.recheck(), StaleWork);
            let outcome = finish_retained_collection(tx, &found, lesson.as_ref(), permit)?;
            settle_receipt(tx, id, &found, outcome)?;
            outcome
        }
        Prepared::Replay(_) | Prepared::NeedPosition(_) => return Err(StaleWork.into()),
    };
    settle_turn(tx, &found, false)?;
    Ok((outcome.to_owned(), admissions))
}

fn settle_turn(tx: &Transaction<'_>, found: &Occurrence, postponed: bool) -> Result<()> {
    tx.execute(
        "UPDATE simple_tactic_phase SET reviewed_first=NOT ?1
         WHERE singleton=1 AND reviewed_first=?1",
        [found.review_saved],
    )?;
    tx.execute(
        "UPDATE simple_tactic_scheduling SET
            fresh_turns=CASE WHEN ?3 THEN fresh_turns WHEN ?2 THEN 0 ELSE min(fresh_turns+1,?4) END,
            deferred_archive=CASE WHEN ?3 THEN ?2 ELSE NULL END
         WHERE review_saved=?1",
        params![found.review_saved, found.archive, postponed, FRESH_TURNS],
    )?;
    Ok(())
}

fn finish_retained_collection(
    tx: &Transaction<'_>, found: &Occurrence, lesson: Option<&CollectionLesson>,
    permit: PublicationPermit,
) -> Result<&'static str> {
    let Work { game, ply, fen, .. } = &found.work;
    let Some(lesson) = lesson else {
        // A failed predecessor comparison cannot retire a shared lesson.
        return Ok("kept");
    };
    if catalog::material_verdict_revision(tx, game, *ply)? > found.revision
        || game_mates::has_accepted_mate(tx, game, *ply)?
        || game_mates::has_material_mate(tx, game, *ply, fen, &found.played)?
    {
        return Ok("kept");
    }
    permit.require()?;
    if catalog::active_game_material(tx, game, *ply)? {
        crate::game_tactic_reconcile::link_accepted_study(tx, game, *ply, fen, &found.played)?;
        return Ok("kept");
    }
    let card = chess::id(&["game-puzzle-v1", game, &ply.to_string()]);
    let key = crate::full_line_store::current_game_exercise_key(tx, &card)?;
    let (namespace, id) = key.split_once(':').context("Invalid game exercise key")?;
    let exercise = crate::full_line::PublishedExercise::from_source(
        namespace, id,
        chess::id(&["retained-collection", &serde_json::to_string(&lesson.branches)?]),
        chess::Route { fen: fen.clone(), moves: lesson.branches[0].moves.clone() },
    )?.with_branches(lesson.branches.clone())?;
    let published = crate::game_tactic_publication::publish_saved_material(
        tx, game, *ply, &found.played, lesson.theme.label(), Some(lesson.theme), &exercise,
    )?;
    catalog::accept_material_verdict(tx, game, *ply, found.revision)?;
    Ok(if published { "published" } else { "kept" })
}

fn review_marks(board: &Chess, candidates: &Candidates, lines: &[Root], played: &str) -> Result<Review> {
    let mut review = Review::default();
    if let Some(best) = lines.first().filter(|best| {
        !candidates.forks.is_empty()
            && tactic_qualification::leads_by_clear_margin(lines, &best.first_move)
    }) {
        review.verified_fork = candidates
            .forks
            .iter()
            .find(|fork| fork.movement == best.first_move)
            .cloned();
        if review.verified_fork.is_none() {
            review.better_capture = super::better_capture(
                board,
                played,
                Decision::BestOutsideCandidates(&best.first_move),
            )?
            .map(str::to_owned);
        }
    }
    Ok(review)
}

fn finish_shared(
    tx: &Transaction<'_>, found: &Occurrence, lesson: Option<&SharedLesson>, new_mate: bool,
    permit: PublicationPermit,
) -> Result<&'static str> {
    use crate::{full_line::PublishedExercise, game_tactic_publication::{QualifiedGameTactic, publish_qualified_game_tactic}};
    let Work { game, ply, fen, .. } = &found.work;
    let accepted_mate = game_mates::has_accepted_mate(tx, game, *ply)?;
    let withdraw = !accepted_mate
        && (new_mate || game_mates::has_material_mate(tx, game, *ply, fen, &found.played)?);
    if withdraw && found.collection && catalog::active_game_material(tx, game, *ply)? {
        permit.require()?;
    }
    if new_mate {
        game_mates::accept_material_mate(tx, game, *ply, fen, &found.played)?;
    }
    if withdraw {
        crate::game_tactic_publication::withdraw_material(tx, game, *ply)?;
    }
    if accepted_mate || withdraw {
        return Ok("kept");
    }
    if catalog::material_verdict_revision(tx, game, *ply)? >= found.revision {
        return Ok("kept");
    }
    let Some(lesson) = lesson else {
        // An unresolved or ineligible reassessment cannot discard a previously
        // accepted lesson. The destination still fences old worker proposals.
        catalog::accept_material_verdict(tx, game, *ply, found.revision)?;
        if !found.review_saved {
            games::missed_tactics::accept_material_verdict(tx, game, *ply, found.revision)?;
        }
        return Ok("kept");
    };
    let demonstration = lesson.demonstrations.first();
    permit.require()?;
    let card = chess::id(&["game-puzzle-v1", game, &ply.to_string()]);
    let route = chess::Route { fen: fen.clone(), moves: lesson.branches[0].moves.clone() };
    let version = chess::id(&[
        "shared-game-tactic-2", &serde_json::to_string(&lesson.branches)?,
        &serde_json::to_string(&lesson.demonstrations)?, lesson.theme.label(),
    ]);
    let key = crate::full_line_store::current_game_exercise_key(tx, &card)?;
    let (namespace, id) = key.split_once(':').context("Invalid game exercise key")?;
    let exercise = PublishedExercise::from_source(namespace, id, version, route)?
        .with_branches(lesson.branches.clone())?;
    let day = games::archived_source_day(tx, game)?;
    let published = publish_qualified_game_tactic(tx, QualifiedGameTactic {
        game, ply: *ply, played: &found.played, label: lesson.theme.label(), theme: lesson.theme, day, exercise: &exercise,
        demonstration: demonstration.map_or(&[], |proof| proof.moves.as_slice()),
        material_gain: demonstration.map(|proof| proof.gain),
        existing_study_card: None,
        verdict: games::missed_tactics::Verdict::Material { revision: found.revision, scores: None },
    })?;
    if !published {
        catalog::accept_material_verdict(tx, game, *ply, found.revision)?;
        if !found.review_saved {
            games::missed_tactics::accept_material_verdict(tx, game, *ply, found.revision)?;
        }
        game_mates::settle_material_audit(tx, &card, "withdrawn")?;
        return Ok("kept");
    }
    if !lesson.demonstrations.is_empty() {
        game_tactic_feedback::publish_demonstrations(tx, &exercise, &lesson.demonstrations)?;
    }
    let root = &exercise.route().moves[0];
    let version = exercise.version();
    let played = &found.played;
    let evidence = &lesson.evidence;
    match &lesson.markup {
        Some(super::LessonFeedback::ForkTargets(targets)) =>
            game_tactic_feedback::publish(tx, &card, fen, root, version, played, evidence, targets)?,
        Some(super::LessonFeedback::Arrows(arrows)) =>
            game_tactic_feedback::publish_with_arrows(tx, &card, fen, root, version, played, evidence, arrows)?,
        None => game_tactic_feedback::publish_capture(tx, &card, fen, root, version, played, evidence)?,
    }
    catalog::accept_material_verdict(tx, game, *ply, found.revision)?;
    if !found.review_saved {
        games::missed_tactics::accept_material_verdict(tx, game, *ply, found.revision)?;
    }
    if matches!(game_mates::material_claim(tx, game, *ply)?,
        game_mates::MaterialClaim::AwaitingCapture | game_mates::MaterialClaim::AwaitingMateAudit)
    {
        game_mates::settle_material_audit(tx, &card, "replaced")?;
    }
    Ok("published")
}

fn finish(
    tx: &Transaction<'_>,
    found: &Occurrence,
    lesson: Option<&Lesson>,
    permit: PublicationPermit,
) -> Result<&'static str> {
    let Work { game, ply, fen, .. } = &found.work;
    let claim = game_mates::material_claim(tx, game, *ply)?;
    let held = claim == game_mates::MaterialClaim::Held;
    let retained_mate = !held && game_mates::has_material_mate(tx, game, *ply, fen, &found.played)?;
    let lesson = if retained_mate {
        games::missed_tactics::withdraw_material_review(tx, game, *ply)?;
        None
    } else {
        lesson
    };
    let card = chess::id(&["game-puzzle-v1", game, &ply.to_string()]);
    let outcome = if held {
        "kept"
    } else {
        match lesson {
            Some(Lesson::Capture { answers, .. }) if answers.contains(&found.played) => {
                permit.require()?;
                crate::game_tactic_publication::exclude_material(tx, game, *ply)?;
                "kept"
            }
            Some(Lesson::Capture { answers, evidence }) => {
                permit.require()?;
                catalog::apply_simple_game_capture(tx, game, *ply, fen, &found.played, answers)?;
                super::publish_capture_feedback(tx, &card, fen, answers, &found.played, evidence)?;
                "published"
            }
            Some(Lesson::Line {
                exercise,
                label,
                feedback,
                evidence,
            }) => {
                permit.require()?;
                catalog::publish_game_discovery(
                    tx,
                    game,
                    *ply,
                    &found.played,
                    exercise,
                    &exercise.route().moves[..1],
                    label,
                )?;
                let best = &exercise.route().moves[0];
                match feedback {
                    super::LessonFeedback::ForkTargets(targets) => {
                        game_tactic_feedback::publish(
                            tx,
                            &card,
                            fen,
                            best,
                            exercise.version(),
                            &found.played,
                            evidence,
                            targets,
                        )?;
                    }
                    super::LessonFeedback::Arrows(arrows) => {
                        game_tactic_feedback::publish_with_arrows(
                            tx,
                            &card,
                            fen,
                            best,
                            exercise.version(),
                            &found.played,
                            evidence,
                            arrows,
                        )?;
                    }
                }
                "published"
            }
            None => {
                if catalog::active_game_material(tx, game, *ply)? {
                    permit.require()?;
                    catalog::withdraw_game_material_at(tx, game, *ply)?;
                    game_puzzles::withdraw_material(tx, game, *ply)?;
                }
                "kept"
            }
        }
    };
    if outcome == "published" {
        catalog::publish_game_puzzle_day(tx, &card, games::archived_source_day(tx, game)?)?;
        crate::game_tactic_reconcile::link_accepted_study(tx, game, *ply, fen, &found.played)?;
    }
    if matches!(
        claim,
        game_mates::MaterialClaim::AwaitingCapture | game_mates::MaterialClaim::AwaitingMateAudit
    ) {
        game_mates::settle_material_audit(
            tx,
            &card,
            if outcome == "published" {
                "replaced"
            } else {
                "withdrawn"
            },
        )?;
    }
    Ok(outcome)
}

fn save_review(tx: &Transaction<'_>, found: &Occurrence, review: &Review) -> Result<()> {
    let Work { game, ply, fen, .. } = &found.work;
    if review.learner_mate {
        return Ok(());
    }
    if game_mates::has_accepted_mate(tx, game, *ply)?
        || game_mates::has_material_mate(tx, game, *ply, fen, &found.played)?
    {
        return games::missed_tactics::withdraw_material_review(tx, game, *ply);
    }
    save_review_marks(tx, found, review)?;
    save_missed_review(tx, found, review.missed.as_ref())?;
    // Predecessor reviews stop before proving any equivalent played move.
    // Only an accepted miss carries an observation, never a negative fact.
    if found.revision == 1 && review.missed.is_some() && review.opportunity.as_ref()
        .is_some_and(|opportunity| opportunity.outcome == Outcome::Missed)
    {
        record_observation(tx, found, review)?;
    }
    Ok(())
}

fn save_review_marks(tx: &Transaction<'_>, found: &Occurrence, review: &Review) -> Result<()> {
    let Work { game, ply, .. } = &found.work;
    games::reconcile_material_review(
        tx,
        game,
        *ply,
        review
            .verified_fork
            .as_ref()
            .map(|fork| (fork.piece, fork.movement.as_str())),
        review.better_capture.as_deref(),
    )
}

fn save_missed_review(tx: &Transaction<'_>, found: &Occurrence, missed: Option<&Missed>) -> Result<()> {
    let Work { game, ply, .. } = &found.work;
    if let Some(review) = missed {
        games::missed_tactics::publish(
            tx,
            games::missed_tactics::Finding {
                game,
                ply: *ply,
                played: &found.played,
                motif: review.motif,
                continuation: &review.moves,
            },
            games::missed_tactics::Verdict::Material {
                revision: found.revision,
                scores: Some(games::missed_tactics::MaterialScores {
                    played: review.played_cp, chosen: review.chosen_cp, best: review.best_cp,
                }),
            },
        )?;
    } else {
        games::missed_tactics::withdraw(tx, game, *ply, found.revision)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn apply(tx: &Transaction<'_>, work: &Work, prepared: &Prepared, permit: PublicationPermit, now: i64) -> Result<String> {
        super::apply(tx, work, prepared, permit, now).map(|(outcome, _)| outcome)
    }

    const FORK_AND_CAPTURE: &str = "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15";

    pub(super) fn scores(board: &Chess, values: &[(&str, i32)]) -> Vec<Root> {
        let side = if board.turn() == Color::White {
            Side::White
        } else {
            Side::Black
        };
        let mut lines = chess::legal(board)
            .into_iter()
            .map(|first_move| {
                let learner_cp = values
                    .iter()
                    .find(|(root, _)| *root == first_move)
                    .map_or(-500, |(_, cp)| *cp);
                let white = if side == Side::White {
                    learner_cp
                } else {
                    -learner_cp
                };
                Root {
                    first_move,
                    score: Score::Centipawns { white },
                }
            })
            .collect::<Vec<_>>();
        lines.sort_by_key(|line| std::cmp::Reverse(line.score.order(side)));
        lines
    }

    #[test]
    fn compact_receipts_keep_replay_and_release_only_after_accepted_reuse() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("receipts.sqlite3");
        let mut db = db::Database::init(&path)?;
        let fen = "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1";
        let board = chess::position(fen)?;
        let finding = SimpleFinding {
            exchange: None, ply: 0, position: chess::position_id(&board), fen: fen.into(),
            played: "e1e2".into(), legal: chess::legal(&board), captures: vec!["a1a5".into()],
            forks: vec![], lines: vec![],
        };
        let frame = serde_json::to_string(&scores(&board, &[("a1a5", 400)]))?;
        let compact = |db: &Connection, id| -> Result<bool> {
            Ok(db.query_row(
                "SELECT candidates='{}' AND legal='[]' AND scores='[]' AND engine IS NULL
                 AND followups IS NULL AND exchange_progress IS NULL AND exchange_variations IS NULL
                 AND outcome='kept' FROM simple_game_tactic_work WHERE id=?1",
                [id], |row| row.get(0),
            )?)
        };
        let tx = db.transaction()?;
        for (game, revision) in [("current", 2), ("reserved", 1), ("unavailable", 1)] {
            games::test_puzzle_game(&tx, game, Some("2026.12.26"))?;
            assert_eq!(record(&tx, revision, game, &finding, false)?, 1);
            let id = tx.last_insert_rowid();
            let original = occurrence(&tx, id)?.context("new search")?;
            assert_eq!(serde_json::from_str::<Value>(&original.candidates)?,
                json!({"captures":["a1a5"],"forks":[],"lines":[]}));
            assert_eq!(original.legal, finding.legal);
            tx.execute(
                "UPDATE simple_game_tactic_work SET cursor=?2,scores=?3,engine='fixture',review_saved=1,
                 exchange_progress='{}',exchange_variations='[]',followups='[]',generation=1 WHERE id=?1",
                params![id, finding.legal.len(), frame],
            )?;
            tx.execute("INSERT INTO simple_tactic_previous_generation VALUES(?1,0,1)", [id])?;
            if game == "reserved" {
                tx.execute("INSERT INTO game_puzzle_reuse_pending(work,archive) VALUES(?1,0)", [id])?;
            }
            let work = occurrence(&tx, id)?.context("scored search")?.work;
            let verdict = if revision == 2 { Prepared::Shared(None, false) } else { Prepared::Finish(None) };
            tx.flush_prepared_statement_cache();
            if game != "reserved" {
                tx.authorizer(Some(|context: AuthContext<'_>| match context.action {
                    AuthAction::Read { table_name: "game_puzzle_reuse_pending", .. } => Authorization::Deny,
                    _ => Authorization::Allow,
                }));
            }
            assert_eq!(apply(&tx, &work, &verdict, PublicationPermit::Granted, 0)?, "kept");
            tx.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
            assert_eq!(compact(&tx, id)?, game == "current");
            if game == "reserved" {
                advance_collection_reuse(&tx, 0, CollectionAdmission::RecentOnly)?;
                assert!(compact(&tx, id)?);
                let shared: String = tx.query_row(
                    "SELECT scores FROM simple_game_tactic_work WHERE game_id=?1 AND collection_detector_revision=1",
                    [game], |r| r.get(0),
                )?;
                assert_eq!(shared, frame);
            }
            let before = tx.total_changes();
            for accepted in [&work, &original.work] {
                assert!(matches!(prepare(&tx, accepted, &Evidence::Terminal, &[],
                    Instant::now() + Duration::from_secs(2))?, Prepared::Replay(_)));
                assert_eq!(apply(&tx, accepted, &verdict, PublicationPermit::Probe, 0)?, "kept");
            }
            assert_eq!(tx.total_changes(), before);
            let mut stale = original.work;
            stale.kind = FindingKind::Simple { id, cursor: 2, generation: 0 };
            assert!(matches!(addressed(&tx, &stale), Err(e) if e.is::<StaleWork>()));
        }
        tx.commit()?;
        Ok(())
    }

    #[test]
    fn permanent_material_retirement_fences_late_receipts_and_reintake() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = db::Database::init(&dir.path().join("retirement.sqlite3"))?;
        let tx = db.transaction()?;
        let game = "corrected-date";
        games::test_puzzle_game(&tx, game, Some("2026.12.26"))?;
        let fen = "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1";
        let board = chess::position(fen)?;
        let finding = SimpleFinding {
            exchange: None, ply: 0, position: chess::position_id(&board), fen: fen.into(),
            played: "e1e2".into(), legal: chess::legal(&board), captures: vec!["a1a5".into()],
            forks: vec![], lines: vec![],
        };
        record(&tx, 2, game, &finding, false)?;
        let id = tx.last_insert_rowid();
        let prior: Work = serde_json::from_value(offer(&tx, 0, CollectionAdmission::RecentOnly)?["work"].clone())?;
        apply(&tx, &prior, &Prepared::Restart, PublicationPermit::Probe, 0)?;
        let accepted = occurrence(&tx, id)?.context("restarted search")?.work;
        let score = Prepared::Score {
            scores: serde_json::to_string(&scores(&board, &[])[..1])?,
            engine: "fixture".into(),
            variations: None,
        };
        apply(&tx, &accepted, &score, PublicationPermit::Probe, 1)?;
        let work = occurrence(&tx, id)?.context("next root")?.work;
        tx.execute("INSERT INTO retired_material_game(game_id) VALUES(?1)", [game])?;
        let before = tx.total_changes();
        assert!(offer(&tx, 2, CollectionAdmission::RecentOnly)?["work"].is_null());
        assert_eq!(record(&tx, 3, game, &finding, false)?, 0);
        assert_eq!(record_collection(&tx, 1, game, &finding, false, false)?.changed, 0);
        assert!(matches!(retry(&tx, &work, Failure::Busy, 0), Err(e) if e.is::<StaleWork>()));
        assert!(matches!(apply(&tx, &work, &Prepared::Shared(None, false), PublicationPermit::Granted, 0),
            Err(e) if e.is::<StaleWork>()));
        assert_eq!(tx.total_changes(), before);
        assert_eq!(tx.execute(COMPACT_RECEIPT, (id, "retired"))?, 1);
        let before = tx.total_changes();
        let deadline = Instant::now() + Duration::from_secs(2);
        for receipt in [&prior, &accepted] {
            assert!(matches!(prepare(&tx, receipt, &Evidence::Terminal, &[], deadline)?,
                Prepared::Replay(value) if value == "kept"));
            assert_eq!(apply(&tx, receipt, &score, PublicationPermit::Probe, 2)?, "kept");
            retry(&tx, receipt, Failure::Busy, 2)?;
        }
        assert!(matches!(prepare(&tx, &work, &Evidence::Terminal, &[], deadline),
            Err(e) if e.is::<StaleWork>()));
        assert!(matches!(retry(&tx, &work, Failure::Busy, 2), Err(e) if e.is::<StaleWork>()));
        assert!(matches!(apply(&tx, &work, &score, PublicationPermit::Probe, 2),
            Err(e) if e.is::<StaleWork>()));
        assert_eq!(reuse_shared_frame(&tx, id, true)?, 0);
        assert_eq!(tx.total_changes(), before);
        Ok(())
    }

    #[test]
    fn collection_permissions_do_not_read_runner_control_or_gate_ordinary_work() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("collection-admission.sqlite3");
        let mut db = db::Database::init(&path)?;
        let fen = "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1";
        let board = chess::position(fen)?;
        let finding = SimpleFinding {
            exchange: None,
            ply: 0,
            position: chess::position_id(&board),
            fen: fen.into(),
            played: "e1e2".into(),
            legal: chess::legal(&board),
            captures: vec!["a1a5".into()],
            forks: vec![],
            lines: vec![],
        };
        let tx = db.transaction()?;
        for game in ["collection", "ordinary", "recent-reuse", "archive-reuse"] {
            games::test_puzzle_game(&tx, game, None)?;
        }
        record_collection(&tx, 1, "collection", &finding, true, false)?;
        record(&tx, 1, "ordinary", &finding, true)?;
        tx.execute("UPDATE simple_game_tactic_work SET review_saved=1 WHERE game_id='ordinary'", [])?;
        for (game, archive) in [("recent-reuse", false), ("archive-reuse", true)] {
            record(&tx, 1, game, &finding, archive)?;
            tx.execute(
                "INSERT INTO game_puzzle_reuse_pending(work,archive)
                 SELECT id,?2 FROM simple_game_tactic_work WHERE game_id=?1 AND revision=1",
                params![game, archive],
            )?;
        }
        tx.execute("UPDATE simple_tactic_phase SET reviewed_first=1", [])?;
        tx.execute("UPDATE simple_tactic_scheduling SET fresh_turns=?1 WHERE review_saved=1", [FRESH_TURNS])?;
        tx.commit()?;

        // Install the authorizer on a fresh connection so statement preparation
        // detects every attempt to read the Runner's private archive control.
        drop(db);
        let mut db = db::Database::open(&path)?;
        let reads = Arc::new(AtomicUsize::new(0));
        let denied = Arc::clone(&reads);
        db.authorizer(Some(move |context: AuthContext<'_>| match context.action {
            AuthAction::Read { table_name: "game_puzzle_archive", .. } => {
                denied.fetch_add(1, Ordering::Relaxed);
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }));
        let offered = |permission| -> Result<String> {
            let reply = super::super::worker_shared_offer(&db, 0, permission)?;
            let work: Work = serde_json::from_value(reply["work"].clone())?;
            Ok(work.game)
        };
        assert_eq!(offered(CollectionAdmission::RecentOnly)?, "ordinary");
        assert_eq!(offered(CollectionAdmission::RecentAndArchive)?, "collection");
        let tx = db.transaction()?;
        let fallback = advance_collection_reuse(&tx, 1, CollectionAdmission::RecentOnly)?;
        assert_eq!((fallback.findings, fallback.searches), (1, 0));
        let count_pending = || -> Result<i64> {
            Ok(tx.query_row("SELECT count(*) FROM game_puzzle_reuse_pending", [], |row| row.get(0))?)
        };
        assert_eq!(count_pending()?, 1);
        let fresh_created: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM simple_game_tactic_work WHERE game_id='recent-reuse' AND collection_detector_revision IS NOT NULL)",
            [], |row| row.get(0),
        )?;
        assert!(fresh_created, "Unavailable score reuse must leave its own scoring admission");
        let fallback = advance_collection_reuse(&tx, 1, CollectionAdmission::RecentAndArchive)?;
        assert_eq!((fallback.findings, fallback.searches), (1, 0));
        assert_eq!(count_pending()?, 0);
        let replay = advance_collection_reuse(&tx, 1, CollectionAdmission::RecentAndArchive)?;
        assert_eq!((replay.findings, replay.searches), (0, 0));
        tx.commit()?;
        assert_eq!(reads.load(Ordering::Relaxed), 0, "Qualification read Runner archive control");
        Ok(())
    }

    #[test]
    fn collection_intake_honors_the_mate_verdict_and_owner_operations() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        // Runtime authorization can identify a table read but not which Rust
        // owner issued SQL when both paths share the same transaction.
        let (production, _) = include_str!("simplest.rs").split_once("#[cfg(test)]\nmod tests").unwrap();
        for foreign_table in ["game_mate_findings", "game_puzzle_collection"] {
            assert!(!production.contains(foreign_table), "Intake accessed foreign table {foreign_table}");
        }

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("collection-intake.sqlite3");
        let db = db::Database::init(&path)?;
        let fen = "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1";
        let board = chess::position(fen)?;
        let finding = SimpleFinding {
            exchange: None,
            ply: 0,
            position: chess::position_id(&board),
            fen: fen.into(),
            played: "e1e2".into(),
            legal: chess::legal(&board),
            captures: vec!["a1a5".into()],
            forks: vec![],
            lines: vec![],
        };
        for game in ["suppressed", "recipe", "withdrawn", "protected", "fenced"] {
            games::test_puzzle_game(&db, game, None)?;
        }
        for game in ["suppressed", "recipe"] {
            db.execute("INSERT INTO tactics(id,name,route,game_id,game_ply) VALUES
                (?1,'Changed capture display title','{}',?1,0)", [game])?;
            db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers,played_move)
                VALUES (?1,'tactic','Hanging piece','white',?2,?3,'[\"a1a5\"]','e1e2')",
                params![game, fen, finding.position])?;
        }
        let tx = db.unchecked_transaction()?;
        for (game, title) in [("saved-line-a", "Old fork label"), ("saved-line-b", "Edited presentation")] {
            let movement = "a1a5".to_owned();
            let exercise = crate::full_line::PublishedExercise::from_source(
                "game-puzzle-fixture", game, "version".into(),
                chess::Route { fen: fen.into(), moves: vec![movement.clone()] },
            )?.with_branches(vec![crate::full_line::Branch {
                moves: vec![movement.clone()], endings: Vec::new(), checkmate_finish: false,
            }])?;
            catalog::publish_game_discovery(
                &tx, game, 0, &finding.played, &exercise, &[movement], title,
            )?;
        }
        tx.commit()?;
        db.execute("INSERT INTO game_mate_findings(game_id,ply,position_id,distance,outcome)
            VALUES ('suppressed',0,?1,1,'covered')", [&finding.position])?;
        let suppressed = game_mates::has_accepted_mate(&db, "suppressed", 0)?;
        let recipe = game_mates::has_accepted_mate(&db, "recipe", 0)?;
        assert!(suppressed);
        assert!(!recipe);
        drop(db);

        let mut db = db::Database::open(&path)?;
        db.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read { table_name: "game_mate_findings" | "learning" | "attempts" | "prepared_queue", .. }
            | AuthAction::Read { table_name: "tactics", column_name: "name" }
            | AuthAction::Read { table_name: "cards", column_name: "title" } =>
                Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let tx = db.transaction()?;
        assert_eq!(record_collection(&tx, 1, "suppressed", &finding, false, suppressed)?.changed, 0);
        assert_eq!(record_collection(&tx, 1, "recipe", &finding, false, recipe)?.changed, 1);
        assert_eq!(record_collection(&tx, 1, "recipe", &finding, false, recipe)?.changed, 0);
        assert!(!game_puzzles::has_occurrence(&tx, "suppressed", 0)?);
        assert!(!game_puzzles::has_occurrence(&tx, "recipe", 0)?);
        let work: Work = serde_json::from_value(offer(&tx, 0, CollectionAdmission::RecentOnly)?["work"].clone())?;
        assert_eq!(work.game, "recipe");
        assert_eq!(apply(&tx, &work, &Prepared::Collection(None), PublicationPermit::Probe, 0)?, "kept");
        for (game, mate) in [("withdrawn", false), ("protected", true)] {
            assert_eq!(record_collection(&tx, 1, game, &finding, false, false)?.changed, 1);
            let branch = crate::full_line::Branch {
                moves: vec!["a1a5".into()], endings: Vec::new(), checkmate_finish: false,
            };
            game_puzzles::publish(&tx, game, 0, None, PuzzleTheme::HangingPiece, &finding.played, fen, vec![branch], mate)?;
            let offered = offer(&tx, 0, CollectionAdmission::RecentOnly)?;
            let work: Work = serde_json::from_value(offered["work"].clone())?;
            assert_eq!(work.game, game);
            assert_eq!(apply(&tx, &work, &Prepared::Collection(None), PublicationPermit::Probe, 0)?, "kept");
            assert!(game_puzzles::has_occurrence(&tx, game, 0)?, "Retained failures leave accepted membership intact");
            let before = tx.total_changes();
            assert_eq!(apply(&tx, &work, &Prepared::Collection(None), PublicationPermit::Probe, 0)?, "kept");
            assert_eq!(tx.total_changes(), before);
        }
        assert_eq!(record_collection(&tx, 1, "fenced", &finding, false, false)?.changed, 1);
        let work: Work = serde_json::from_value(offer(&tx, 0, CollectionAdmission::RecentOnly)?["work"].clone())?;
        assert_eq!(work.game, "fenced");
        catalog::accept_material_verdict(&tx, "fenced", 0, 2)?;
        games::missed_tactics::accept_material_verdict(&tx, "fenced", 0, 2)?;
        let lesson = CollectionLesson::captures(PuzzleTheme::HangingPiece, vec!["a1a5".into()]);
        assert_eq!(apply(&tx, &work, &Prepared::Collection(Some(lesson)), PublicationPermit::Probe, 0)?, "kept");
        assert!(!game_puzzles::has_occurrence(&tx, "fenced", 0)?);
        assert!(!catalog::active_game_material(&tx, "fenced", 0)?);
        tx.commit()?;
        Ok(())
    }

    #[test]
    fn collection_excludes_found_and_collects_missed_with_exact_score_resume() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("material.sqlite3");
        let mut db = db::Database::init(&path)?;
        let fen = "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1";
        let board = chess::position(fen)?;
        let roots = scores(&board, &[("a1a5", 400)]);
        let legal = chess::legal(&board);
        for (name, played, found) in [("found", "a1a5", true), ("missed", "e1e2", false)] {
            let tx = db.transaction()?;
            games::test_puzzle_game(&tx, name, None)?;
            let finding = SimpleFinding {
                exchange: None,
                ply: 0, position: chess::position_id(&board), fen: fen.into(), played: played.into(),
                legal: legal.clone(), captures: vec!["a1a5".into()], forks: vec![], lines: vec![],
            };
            assert_eq!(record_collection(&tx, 1, name, &finding, true, false)?.changed, 1);
            assert_eq!(record_collection(&tx, 1, name, &finding, true, false)?.changed, 0);
            tx.commit()?;
            let mut completed = false;
            for index in 0..=legal.len() {
                let next = offer(&db, 0, CollectionAdmission::RecentAndArchive)?;
                let work: Work = serde_json::from_value(next["work"].clone())?;
                let evidence = if let Some(root) = next["root"].as_str() {
                    Evidence::Evaluated {
                        depth: DEPTH, engine: "fixture".into(),
                        lines: roots.iter().filter(|line| line.first_move == root).cloned().collect(),
                    }
                } else {
                    Evidence::Terminal
                };
                assert_eq!(work.game, name);
                let prepared = prepare(&db, &work, &evidence, &[], Instant::now() + Duration::from_secs(2))?;
                let tx = db.transaction()?;
                let before = tx.total_changes();
                completed = match apply(&tx, &work, &prepared, PublicationPermit::Probe, 0) {
                    Ok(outcome) => {
                        assert_ne!(outcome, "published", "Retained collection requires Queue pacing");
                        false
                    }
                    Err(error) if error.is::<super::super::NeedsPacing>() => {
                        assert_eq!(tx.total_changes(), before, "The probe leaves the receipt and offers intact");
                        assert!(!game_puzzles::has_occurrence(&tx, name, 0)?);
                        apply(&tx, &work, &prepared, PublicationPermit::Granted, 0)? == "published"
                    }
                    Err(error) => return Err(error),
                };
                let before = tx.total_changes();
                apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?;
                assert_eq!(tx.total_changes(), before, "A committed unit replays with zero writes");
                tx.commit()?;
                if index == 0 {
                    db.execute("UPDATE game_puzzle_archive SET paused=1", [])?;
                    assert!(offer(&db, 0, CollectionAdmission::RecentOnly)?["work"].is_null());
                    drop(db);
                    db = db::Database::open(&path)?;
                    assert!(offer(&db, 0, CollectionAdmission::RecentOnly)?["work"].is_null());
                    db.execute("UPDATE game_puzzle_archive SET paused=0", [])?;
                }
            }
            assert_eq!(completed, !found);
            assert_eq!(game_puzzles::has_occurrence(&db, name, 0)?, !found);
            assert_eq!(catalog::active_game_material(&db, name, 0)?, !found);
            assert_eq!(catalog::material_verdict_revision(&db, name, 0)?, 1);
        }
        for (table, expected) in [
            ("tactics", 1), ("cards", 1), ("learning", 0), ("prepared_queue", 1),
            ("attempts", 0), ("missed_game_tactics", 1),
        ] {
            assert_eq!(db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get::<_, i64>(0))?, expected, "{table}");
        }
        Ok(())
    }

    #[test]
    fn current_mate_precedence_commits_without_practice_membership_lookup() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

        let dir = tempfile::tempdir()?;
        let mut db = db::Database::init(&dir.path().join("mate-review.sqlite3"))?;
        let tx = db.transaction()?;
        let game = "mate-review";
        let fen = "4k3/8/3K4/2Q5/8/8/8/8 w - - 0 1";
        let board = chess::position(fen)?;
        let played = "d6c6";
        let prior = vec!["d6e6".into()];
        games::test_puzzle_game(&tx, game, None)?;
        games::missed_tactics::publish(
            &tx, games::missed_tactics::Finding {
                game, ply: 0, played, motif: "Earlier material", continuation: &prior,
            }, games::missed_tactics::Verdict::Material { revision: 1, scores: None },
        )?;
        game_puzzles::publish(&tx, game, 0, None, PuzzleTheme::Unclassified, played, fen, vec![
            crate::full_line::Branch { moves: prior, endings: vec![], checkmate_finish: false },
        ], false)?;
        let legal = chess::legal(&board);
        record(&tx, 2, game, &SimpleFinding {
            exchange: None, ply: 0, position: chess::position_id(&board), fen: fen.into(),
            played: played.into(), legal: legal.clone(), captures: vec![], forks: vec![], lines: vec![],
        }, false)?;
        let id = tx.last_insert_rowid();
        let frame: Vec<_> = legal.into_iter().map(|movement| Root {
            score: if movement == "c5f5" { Score::Mate { winner: Side::White, moves: 2 } }
                else { Score::Centipawns { white: 0 } },
            first_move: movement,
        }).collect();
        tx.execute("UPDATE simple_game_tactic_work SET cursor=?2,scores=?3,engine='fixture' WHERE id=?1",
            params![id, frame.len(), serde_json::to_string(&frame)?])?;
        let work = occurrence(&tx, id)?.context("Current material work")?.work;
        let prepared = prepare(&tx, &work, &Evidence::Terminal, &[], Instant::now() + Duration::from_secs(5))?;
        assert!(matches!(prepared, Prepared::Shared(None, true)));
        tx.flush_prepared_statement_cache();
        let withdrawal = AtomicBool::new(false);
        tx.authorizer(Some(move |context: AuthContext<'_>| match context.action {
            AuthAction::Select => {
                withdrawal.store(false, Relaxed);
                Authorization::Allow
            }
            AuthAction::Delete { table_name: "game_puzzle_collection" } => {
                withdrawal.store(true, Relaxed);
                Authorization::Allow
            }
            AuthAction::Read { table_name: "game_puzzle_collection", .. } if !withdrawal.load(Relaxed) =>
                Authorization::Deny,
            _ => Authorization::Allow,
        }));
        assert!(game_puzzles::has_mate_occurrence(&tx, game, 0).is_err());
        assert_eq!(apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?, "kept");
        assert!(game_mates::has_material_mate(&tx, game, 0, fen, played)?);
        assert_eq!(tx.query_row("SELECT count(*) FROM missed_game_tactics WHERE game_id=?1",
            [game], |row| row.get::<_, i64>(0))?, 0);
        let before = tx.total_changes();
        assert_eq!(apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?, "kept");
        assert_eq!(tx.total_changes(), before);
        tx.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        assert!(!game_puzzles::has_occurrence(&tx, game, 0)?);
        tx.commit()?;
        Ok(())
    }

    #[test]
    fn retained_collection_mate_withdrawal_uses_queue_pacing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = db::Database::init(&dir.path().join("retained-mate-pacing.sqlite3"))?;
        let tx = db.transaction()?;
        let game = "retained-mate";
        games::test_puzzle_game(&tx, game, None)?;
        let fen = "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1";
        let board = chess::position(fen)?;
        let finding = SimpleFinding {
            exchange: None, ply: 0, position: chess::position_id(&board), fen: fen.into(),
            played: "e1e2".into(), legal: chess::legal(&board), captures: vec!["a1a5".into()],
            forks: vec![], lines: vec![],
        };
        assert_eq!(record_collection(&tx, 1, game, &finding, false, false)?.changed, 1);
        let card = chess::id(&["game-puzzle-v1", game, "0"]);
        let exercise = crate::full_line::PublishedExercise::from_source(
            "game", &card, "saved-material".into(),
            chess::Route { fen: fen.into(), moves: finding.captures.clone() },
        )?.with_branches(vec![crate::full_line::Branch {
            moves: finding.captures.clone(), endings: vec![], checkmate_finish: false,
        }])?;
        crate::game_tactic_publication::publish_saved_material(
            &tx, game, 0, &finding.played, "Hanging piece", Some(PuzzleTheme::HangingPiece), &exercise,
        )?;
        let work: Work = serde_json::from_value(offer(&tx, 0, CollectionAdmission::RecentOnly)?["work"].clone())?;
        let prepared = Prepared::Shared(None, true);
        let before = tx.total_changes();
        let result = apply(&tx, &work, &prepared, PublicationPermit::Probe, 0);
        assert!(matches!(result, Err(error) if error.is::<super::super::NeedsPacing>()));
        assert_eq!(tx.total_changes(), before);
        assert!(catalog::active_game_material(&tx, game, 0)?);
        assert!(!game_mates::has_material_mate(&tx, game, 0, fen, &finding.played)?);

        assert_eq!(apply(&tx, &work, &prepared, PublicationPermit::Granted, 0)?, "kept");
        assert!(!catalog::active_game_material(&tx, game, 0)?);
        assert!(!game_puzzles::has_occurrence(&tx, game, 0)?);
        assert!(game_mates::has_material_mate(&tx, game, 0, fen, &finding.played)?);
        let before = tx.total_changes();
        assert_eq!(apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?, "kept");
        assert_eq!(tx.total_changes(), before);
        tx.commit()?;
        Ok(())
    }

    #[test]
    fn same_piece_found_verdict_is_fixed_before_study_enrollment() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = db::Database::init(&dir.path().join("found-capture.sqlite3"))?;
        let tx = db.transaction()?;
        let game = "found-capture";
        let fen = "6k1/8/8/R2q4/8/8/8/3RK3 w - - 0 1";
        let board = chess::position(fen)?;
        let best = "d1d5";
        let played = "a5d5";
        let finding = SimpleFinding {
            exchange: None, ply: 0, position: chess::position_id(&board), fen: fen.into(),
            played: played.into(), legal: chess::legal(&board), captures: vec![best.into(), played.into()],
            forks: vec![], lines: vec![],
        };
        games::test_puzzle_game(&tx, game, None)?;
        record(&tx, 2, game, &finding, false)?;
        let id = tx.last_insert_rowid();
        let frame = scores(&board, &[(best, 650), (played, 300)]);
        tx.execute("UPDATE simple_game_tactic_work SET cursor=?2,scores=?3,engine='fixture' WHERE id=?1",
            params![id, frame.len(), serde_json::to_string(&frame)?])?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let work = occurrence(&tx, id)?.context("Review work")?.work;
        let prepared = prepare(&tx, &work, &Evidence::Terminal, &[], deadline)?;
        assert_eq!(apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?, "kept");
        let miss_count = || tx.query_row("SELECT count(*) FROM missed_game_tactics WHERE game_id=?1",
            [game], |row| row.get::<_, i64>(0));
        assert_eq!(miss_count()?, 0);
        assert!(!game_puzzles::has_occurrence(&tx, game, 0)?);

        let pending = occurrence(&tx, id)?.context("Unpublished Study work")?.work;
        assert_eq!(apply(&tx, &pending, &Prepared::Restart, PublicationPermit::Probe, 0)?, "kept");
        assert!(matches!(load_exchange_progress(&tx, id)?.reviewed, Some(exchange::ReviewedMotif::Ordinary)));
        tx.execute("UPDATE simple_game_tactic_work SET cursor=?2,scores=?3,engine='second fixture' WHERE id=?1",
            params![id, frame.len(), serde_json::to_string(&frame)?])?;
        let pending = occurrence(&tx, id)?.context("Rescored Study work")?.work;
        let prepared = prepare(&tx, &pending, &Evidence::Terminal, &[], deadline)?;
        assert_eq!(apply(&tx, &pending, &prepared, PublicationPermit::Granted, 0)?, "kept");
        assert_eq!(miss_count()?, 0);
        assert!(!game_puzzles::has_occurrence(&tx, game, 0)?);
        assert!(!catalog::active_game_material(&tx, game, 0)?);
        assert_eq!(catalog::material_verdict_revision(&tx, game, 0)?, 2);
        tx.commit()?;
        Ok(())
    }

    #[test]
    fn retained_collection_settles_catalog_independently_of_games_review() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        let dir = tempfile::tempdir()?;
        let mut db = db::Database::init(&dir.path().join("retained-independent.sqlite3"))?;
        let fen = "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1";
        let board = chess::position(fen)?;
        let finding = SimpleFinding {
            exchange: None, ply: 0, position: chess::position_id(&board), fen: fen.into(),
            played: "e1e2".into(), legal: chess::legal(&board), captures: vec!["a1a5".into()],
            forks: vec![], lines: vec![],
        };
        for (game, newer) in [("newer-review", true), ("unavailable-review", false)] {
            let tx = db.transaction()?;
            games::test_puzzle_game(&tx, game, None)?;
            record_collection(&tx, 1, game, &finding, false, false)?;
            if newer {
                games::missed_tactics::publish(&tx, games::missed_tactics::Finding {
                    game, ply: 0, played: &finding.played, motif: "Current verdict", continuation: &finding.captures,
                }, games::missed_tactics::Verdict::Material { revision: 2, scores: None })?;
                games::missed_tactics::accept_material_verdict(&tx, game, 0, 2)?;
            }
            tx.commit()?;
            let work: Work = serde_json::from_value(offer(&db, 0, CollectionAdmission::RecentOnly)?["work"].clone())?;
            let prepared = Prepared::Collection(Some(CollectionLesson::captures(PuzzleTheme::HangingPiece, finding.captures.clone())));
            if !newer {
                db.flush_prepared_statement_cache();
                db.authorizer(Some(|context: AuthContext<'_>| match context.action {
                    AuthAction::Read { table_name: "missed_game_tactics", .. } => Authorization::Deny,
                    _ => Authorization::Allow,
                }));
            }
            let tx = db.transaction()?;
            assert_eq!(apply(&tx, &work, &prepared, PublicationPermit::Granted, 0)?, "published");
            tx.commit()?;
            let tx = db.transaction()?;
            let before = tx.total_changes();
            assert_eq!(apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?, "published");
            assert_eq!(tx.total_changes(), before);
            tx.commit()?;
            db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
            assert_eq!(catalog::material_verdict_revision(&db, game, 0)?, 1);
            assert_eq!(games::missed_tactics::material_verdict_revision(&db, game, 0)?, if newer { 2 } else { 0 });
            assert!(catalog::active_game_material(&db, game, 0)?);
            assert!(game_puzzles::has_occurrence(&db, game, 0)?);
            if newer {
                assert_eq!(db.query_row("SELECT motif FROM missed_game_tactics WHERE game_id=?1", [game],
                    |row| row.get::<_, String>(0))?, "Current verdict");
            }
        }
        Ok(())
    }

    #[test]
    fn review_only_exchange_commits_and_replays_without_catalog() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("review-only-exchange.sqlite3");
        let mut db = db::Database::init(&path)?;
        let game = "review-only-exchange";
        let fen = "6k1/8/4p3/3q4/8/8/8/3R2K1 w - - 0 1";
        let played = "g1f1";
        let board = chess::position(fen)?;
        let tx = db.transaction()?;
        games::test_puzzle_game(&tx, game, None)?;
        record(&tx, 2, game, &SimpleFinding {
            exchange: None, ply: 0, position: chess::position_id(&board), fen: fen.into(),
            played: played.into(), legal: chess::legal(&board), captures: vec![], forks: vec![],
            lines: vec![],
        }, false)?;
        let id = tx.last_insert_rowid();
        let frame = scores(&board, &[("d1d5", 100), ("g1h2", 75), (played, -100)]);
        tx.execute("UPDATE simple_game_tactic_work SET cursor=?2,scores=?3,engine='fixture' WHERE id=?1",
            params![id, frame.len(), serde_json::to_string(&frame)?])?;
        tx.commit()?;

        let work = occurrence(&db, id)?.context("Games review work")?.work;
        let prepared = Prepared::SharedReview {
            review: Review { missed: Some(Missed {
                motif: "Winning exchange", moves: vec!["d1d5".into(), "e6d5".into()],
                played_cp: Some(-100), chosen_cp: 100, best_cp: 100,
            }), ..Review::default() },
            gain: Some(4), may_enroll: false, motif: exchange::ReviewedMotif::Exchange,
        };
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Insert { table_name: "catalog_game_material_verdicts" } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let tx = db.transaction()?;
        assert_eq!(apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?, "kept");
        tx.commit()?;
        let tx = db.transaction()?;
        let before = tx.total_changes();
        assert_eq!(apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?, "kept");
        assert_eq!(tx.total_changes(), before);
        tx.commit()?;
        let read_review = |db: &Connection| -> Result<(String, i16, i64)> {
            Ok(db.query_row(
                "SELECT m.movement,e.material_gain,m.best_cp FROM missed_game_tactics m
                 JOIN game_review_exercise e ON e.game=m.game_id AND e.ply=m.ply
                 WHERE m.game_id=?1 AND m.ply=0", [game],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?)
        };
        let accepted = read_review(&db)?;
        assert_eq!(accepted, ("d1d5".into(), 4, 100));
        assert_eq!(games::missed_tactics::material_verdict_revision(&db, game, 0)?, 2);
        assert_eq!(catalog::material_verdict_revision(&db, game, 0)?, 0);

        let seal = occurrence(&db, id)?.context("Separate Catalog verdict work")?.work;
        let prepared = prepare(&db, &seal, &Evidence::Terminal, &[], Instant::now() + Duration::from_secs(5))?;
        assert!(matches!(prepared, Prepared::Shared(None, false)));
        let tx = db.transaction()?;
        assert!(apply(&tx, &seal, &prepared, PublicationPermit::Probe, 0).is_err());
        tx.rollback()?;
        assert_eq!(read_review(&db)?, accepted);

        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        let tx = db.transaction()?;
        assert_eq!(apply(&tx, &seal, &prepared, PublicationPermit::Probe, 0)?, "kept");
        tx.commit()?;
        assert_eq!(read_review(&db)?, accepted);
        assert_eq!(catalog::material_verdict_revision(&db, game, 0)?, 2);
        assert!(!game_puzzles::has_occurrence(&db, game, 0)?);
        assert!(!catalog::active_game_material(&db, game, 0)?);
        Ok(())
    }

    #[test]
    fn qualified_exchange_enrolls_without_a_matching_games_projection() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        let dir = tempfile::tempdir()?;
        let mut db = db::Database::init(&dir.path().join("optional-review-link.sqlite3"))?;
        let fen = "6k1/8/4p3/R2q4/8/8/8/3R2K1 w - - 0 1";
        let board = chess::position(fen)?;
        let root = "d1d5";
        let played = "g1f1";
        let alternative = "a5d5";
        let proof = vec![root.into(), "e6d5".into(), alternative.into()];
        let frame = scores(&board, &[(root, 100), (alternative, 80), (played, -100)]);
        for (game, variation, deny_projection) in [
            ("unavailable", proof.clone(), true),
            ("divergent", vec![root.into()], false),
            ("compatible", proof.clone(), false),
        ] {
            let tx = db.transaction()?;
            games::test_puzzle_game(&tx, game, None)?;
            record(&tx, 2, game, &SimpleFinding {
                exchange: None, ply: 0, position: chess::position_id(&board), fen: fen.into(),
                played: played.into(), legal: chess::legal(&board), captures: vec![], forks: vec![], lines: vec![],
            }, false)?;
            let id = tx.last_insert_rowid();
            tx.execute("UPDATE simple_game_tactic_work SET cursor=?2,review_saved=1,scores=?3,engine='fixture' WHERE id=?1",
                params![id, frame.len(), serde_json::to_string(&frame)?])?;
            games::missed_tactics::publish(&tx, games::missed_tactics::Finding {
                game, ply: 0, played, motif: "Winning exchange", continuation: &variation,
            }, games::missed_tactics::Verdict::Material { revision: 2, scores: None })?;
            games::missed_tactics::accept_material_verdict(&tx, game, 0, 2)?;
            tx.commit()?;
            let pending = occurrence(&db, id)?.context("Paced exchange lesson")?.work;
            let lesson = Prepared::Shared(Some(SharedLesson {
                theme: PuzzleTheme::WinningExchange,
                branches: [root, alternative].into_iter().map(|answer| crate::full_line::Branch {
                    moves: vec![answer.into()], endings: vec![], checkmate_finish: false,
                }).collect(),
                demonstrations: vec![
                    game_tactic_feedback::Demonstration { moves: proof.clone(), gain: 5 },
                    game_tactic_feedback::Demonstration { moves: vec![alternative.into(), "e6d5".into(), root.into()], gain: 5 },
                ],
                markup: None,
                evidence: Evidence::Evaluated { depth: DEPTH, engine: "fixture".into(), lines: frame.clone() },
            }), false);
            if deny_projection {
                db.flush_prepared_statement_cache();
                db.authorizer(Some(|context: AuthContext<'_>| match context.action {
                    AuthAction::Read { table_name: "missed_game_tactics", .. } => Authorization::Deny,
                    _ => Authorization::Allow,
                }));
            }
            let tx = db.transaction()?;
            assert_eq!(apply(&tx, &pending, &lesson, PublicationPermit::Granted, 0)?, "published");
            tx.commit()?;
            db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
            assert!(catalog::active_game_material(&db, game, 0)?);
            assert!(game_puzzles::has_occurrence(&db, game, 0)?);
            assert_eq!(db.query_row("SELECT continuation FROM missed_game_tactics WHERE game_id=?1", [game],
                |row| row.get::<_, String>(0))?, serde_json::to_string(&variation)?);
            assert_eq!(db.query_row("SELECT EXISTS(SELECT 1 FROM game_review_exercise WHERE game=?1 AND puzzle IS NOT NULL)",
                [game], |row| row.get::<_, bool>(0))?, game == "compatible");
            if game == "compatible" {
                let card = chess::id(&["game-puzzle-v1", game, "0"]);
                let exercise = crate::full_line_store::game_exercise_for_card(&db, &card)?.context("Accepted exercise")?;
                assert_eq!(exercise.route().moves, [root]);
                for accepted in [root, alternative] {
                    crate::study_store::issue(&db, Some((&card, "tactic")))?;
                    let state = crate::study_store::state(&db)?.context("Issued Study activity")?;
                    let play = crate::full_line_store::for_review(&db, state)?.context("Issued full-line play")?;
                    let dataset = db::dataset(&db)?;
                    let reply = crate::review::move_full_line(&mut db, crate::full_line::Move {
                        dataset, play, step: 0, played: Some(accepted.into()),
                    }, crate::review::FullLineSurface::Study)?;
                    let result = serde_json::to_value(reply)?;
                    assert_eq!(result["result"]["rating"], "Good");
                    assert_eq!(result["solution"]["moves"][0], accepted);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn near_best_safe_capture_remains_visible_without_a_unique_study_answer() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let dir = tempfile::tempdir()?;
        let mut db = db::Database::init(&dir.path().join("safe-capture.sqlite3"))?;
        let tx = db.transaction()?;
        let game = "safe-capture";
        let fen = "6k1/r7/4p3/3r4/5N2/8/8/R5K1 w - - 0 1";
        let board = chess::position(fen)?;
        let quiet = "g1f2";
        let clean = "a1a7";
        let exchange = "f4d5";
        assert!(chess::clean_piece_capture(&board, chess::parse_move(&board, clean)?));
        let finding = SimpleFinding {
            exchange: Some(crate::scanner::ExchangeCandidates {
                start: fen.into(), history: vec![], complete: true,
                roots: vec![crate::scanner::ExchangeCandidate { gain: 2, witness: vec![exchange.into(), "e6d5".into()] }],
            }),
            ply: 0, position: chess::position_id(&board), fen: fen.into(), played: quiet.into(),
            legal: chess::legal(&board), captures: vec![clean.into()], forks: vec![], lines: vec![],
        };
        games::test_puzzle_game(&tx, game, None)?;
        record(&tx, 2, game, &finding, false)?;
        let id = tx.last_insert_rowid();
        let frame = scores(&board, &[(exchange, 400), (clean, 390), (quiet, 100)]);
        tx.execute("UPDATE simple_game_tactic_work SET cursor=?2,scores=?3,engine='fixture' WHERE id=?1",
            params![id, frame.len(), serde_json::to_string(&frame)?])?;
        let work = occurrence(&tx, id)?.context("Current material work")?.work;
        let prepared = prepare(&tx, &work, &Evidence::Terminal, &[], Instant::now() + Duration::from_secs(5))?;
        tx.flush_prepared_statement_cache();
        tx.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read { table_name: "game_puzzle_collection", .. } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        assert!(game_puzzles::has_mate_occurrence(&tx, game, 0).is_err());
        assert_eq!(apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?, "kept");
        tx.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        assert_eq!(tx.query_row("SELECT movement FROM missed_game_tactics WHERE game_id=?1",
            [game], |row| row.get::<_, String>(0))?, clean);
        assert!(!catalog::active_game_material(&tx, game, 0)?);
        assert!(!game_puzzles::has_occurrence(&tx, game, 0)?);
        tx.commit()?;
        Ok(())
    }

    #[test]
    fn current_review_keeps_better_captures_during_retained_catalog_settlement() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = db::Database::init(&dir.path().join("material-review.sqlite3"))?;
        let game = "review";
        let fen = "4k3/2q5/1B2n3/7r/6N1/8/8/4R1K1 w - - 0 1";
        let board = chess::position(fen)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        let finding = SimpleFinding {
            exchange: None, ply: 0, position: chess::position_id(&board), fen: fen.into(),
            played: "g1f1".into(), legal: chess::legal(&board), captures: vec!["b6c7".into()],
            forks: forks::roots(&board, deadline)?, lines: vec![],
        };
        let tx = db.transaction()?;
        games::test_puzzle_game(&tx, game, None)?;
        record(&tx, 1, game, &finding, false)?;
        let prior = tx.last_insert_rowid();
        record(&tx, 2, game, &finding, false)?;
        let current = tx.last_insert_rowid();
        let card = chess::id(&["game-puzzle-v1", game, "0"]);
        let saved = crate::full_line::PublishedExercise::from_source(
            "game", &card, "old".into(), chess::Route { fen: fen.into(), moves: finding.captures.clone() },
        )?.with_branches(vec![crate::full_line::Branch {
            moves: finding.captures.clone(), endings: vec![], checkmate_finish: false,
        }])?;
        crate::game_tactic_publication::publish_saved_material(
            &tx, game, 0, &finding.played, "Old explanation", None, &saved,
        )?;
        let frame = scores(&board, &[("b6c7", 400), ("g4f6", 0)]);
        for id in [prior, current] {
            tx.execute(
                "UPDATE simple_game_tactic_work SET cursor=?2,scores=?3,engine='fixture',review_saved=?4 WHERE id=?1",
                params![id, frame.len() + usize::from(id == prior), serde_json::to_string(&frame)?, id == prior],
            )?;
        }
        let last_probe = 2 * (exchange::DEFENSE_LIMIT + exchange::TEACHING_LIMIT);
        tx.execute("UPDATE simple_game_tactic_work SET exchange_step=?2 WHERE id=?1", params![current, last_probe])?;
        let work = occurrence(&tx, current)?.context("Current material work")?.work;
        let accepted = prepare(&tx, &work, &Evidence::Terminal, &[], deadline)?;
        assert_eq!(apply(&tx, &work, &accepted, PublicationPermit::Probe, 0)?, "kept");
        assert_eq!(tx.query_row("SELECT movement FROM game_better_captures WHERE game_id=?1", [game],
            |row| row.get::<_, String>(0))?, "b6c7");
        assert_eq!(catalog::material_verdict_revision(&tx, game, 0)?, 0);
        assert_eq!(games::missed_tactics::material_verdict_revision(&tx, game, 0)?, 2);
        assert_eq!(tx.query_row("SELECT exchange_step FROM simple_game_tactic_work WHERE id=?1",
            [current], |row| row.get::<_, usize>(0))?, last_probe + 1);
        let prior = occurrence(&tx, prior)?.context("Retained material work")?.work;
        assert_eq!(apply(&tx, &prior, &Prepared::Finish(None), PublicationPermit::Granted, 0)?, "kept");
        assert_eq!(catalog::material_verdict_revision(&tx, game, 0)?, 1);
        assert!(!catalog::active_game_material(&tx, game, 0)?);
        assert_eq!(tx.query_row("SELECT revision FROM missed_game_tactics WHERE game_id=?1", [game],
            |row| row.get::<_, i64>(0))?, 2);
        assert_eq!(tx.query_row("SELECT count(*) FROM game_review_exercise WHERE game=?1 AND puzzle IS NOT NULL", [game],
            |row| row.get::<_, i64>(0))?, 0);
        tx.commit()?;
        Ok(())
    }

    #[test]
    fn direct_capture_at_thirty_beats_the_higher_scored_fork() -> Result<()> {
        let board = chess::position(FORK_AND_CAPTURE)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let candidates = Candidates {
            exchange: None,
            captures: vec!["d8d4".into()],
            forks: forks::roots(&board, deadline)?,
            lines: Vec::new(),
        };
        for (gap, expected) in [(30, "d8d4"), (31, "d8h4")] {
            let lines = scores(&board, &[("d8h4", 400), ("d8d4", 400 - gap)]);
            let (choice, best, _) = best_material(&board, &candidates, &lines, "a7a6", false, deadline)?
                .context("Expected a material opportunity")?;
            assert_eq!(choice.payoff.movements[0], expected);
            assert_eq!(best, 400);
        }
        let equivalent_play = scores(&board, &[("d8h4", 400), ("d8d4", 375), ("a7a6", 370)]);
        assert!(best_material(&board, &candidates, &equivalent_play, "a7a6", false, deadline)?.is_none());
        Ok(())
    }

    #[test]
    fn ready_archive_continuation_gets_a_turn_after_eight_fresh_commits() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("scheduler.sqlite3");
        let mut db = db::Database::init(&path)?;
        let fen = "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1";
        let board = chess::position(fen)?;
        let finding = SimpleFinding {
            exchange: None,
            ply: 0,
            position: chess::position_id(&board),
            fen: fen.into(),
            played: "e1e2".into(),
            legal: chess::legal(&board),
            captures: vec!["a1a5".into()],
            forks: Vec::new(),
            lines: Vec::new(),
        };
        let enqueue = |db: &mut Connection, game, archive| -> Result<()> {
            let tx = db.transaction()?;
            games::test_puzzle_game(&tx, game, None)?;
            assert_eq!(record(&tx, 1, game, &finding, archive)?, 1);
            tx.commit()?;
            Ok(())
        };
        let step = |db: &mut Connection, game| -> Result<Work> {
            let offered = offer(db, 0, CollectionAdmission::RecentAndArchive)?;
            let work: Work = serde_json::from_value(offered["work"].clone())?;
            assert_eq!(work.game, game);
            let root = offered["root"].as_str().context("Scored root offer")?;
            let evidence = Evidence::Evaluated {
                depth: DEPTH,
                engine: "fixture".into(),
                lines: scores(&board, &[("a1a5", 400)])
                    .into_iter()
                    .filter(|line| line.first_move == root)
                    .collect(),
            };
            let prepared = prepare(
                db,
                &work,
                &evidence,
                &[],
                Instant::now() + Duration::from_secs(5),
            )?;
            let tx = db.transaction()?;
            apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?;
            let after = tx.total_changes();
            apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?;
            assert_eq!(
                tx.total_changes(),
                after,
                "An exact retry cannot spend a turn"
            );
            tx.commit()?;
            Ok(work)
        };

        enqueue(&mut db, "archive-started", true)?;
        step(&mut db, "archive-started")?;
        enqueue(&mut db, "archive-new", true)?;
        for game in ["fresh-1", "fresh-2", "fresh-3"] {
            enqueue(&mut db, game, false)?;
        }
        for _ in 0..8 {
            step(&mut db, "fresh-1")?;
        }
        drop(db);
        let mut db = db::Database::init(&path)?;
        let archive = step(&mut db, "archive-started")?;
        assert!(matches!(
            archive.kind,
            FindingKind::Simple { cursor: 1, .. }
        ));
        step(&mut db, "fresh-1")?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deferred_study_and_game_review_get_turns_across_both_origins() -> Result<()> {
        use crate::{tactic_worker_protocol as wire, tactic_worker_socket, writer::Writer};
        use tokio::net::UnixStream;

        let directory = tempfile::tempdir_in("/tmp")?;
        let path = directory.path().join("fairness.sqlite3");
        let mut db = db::Database::init(&path)?;
        let fen = "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1";
        let board = chess::position(fen)?;
        let finding = SimpleFinding {
            exchange: None,
            ply: 0,
            position: chess::position_id(&board),
            fen: fen.into(),
            played: "e1e2".into(),
            legal: chess::legal(&board),
            captures: vec!["a1a5".into()],
            forks: vec![],
            lines: vec![],
        };
        let evaluated = |root: &str| Evidence::Evaluated {
            depth: DEPTH,
            engine: "fixture".into(),
            lines: scores(&board, &[("a1a5", 400)])
                .into_iter()
                .filter(|line| line.first_move == root)
                .collect(),
        };
        let now = chrono::Utc::now().timestamp();
        let game_day = chrono::Utc::now().date_naive().to_string();
        let ready = [
            ("fresh-study-1", false, true),
            ("fresh-study-2", false, true),
            ("archive-study-1", true, true),
            ("archive-study-2", true, true),
            ("archive-study-3", true, true),
            ("fresh-review", false, false),
            ("archive-review", true, false),
        ];
        for (game, archive, reviewed) in ready {
            let tx = db.transaction()?;
            games::test_puzzle_game(&tx, game, Some(&game_day))?;
            record(&tx, 1, game, &finding, archive)?;
            let id = tx.last_insert_rowid();
            if reviewed {
                for evidence in finding.legal.iter().map(|root| evaluated(root))
                    .chain([Evidence::Terminal])
                {
                    let work = occurrence(&tx, id)?.context("Seeded occurrence")?.work;
                    let prepared = prepare(&tx, &work, &evidence, &[], Instant::now() + Duration::from_secs(5))?;
                    apply(&tx, &work, &prepared, PublicationPermit::Probe, now)?;
                }
            }
            tx.commit()?;
        }
        // A saturated Study-phase quantum is possible with fresh fork follow-up turns.
        db.execute(
            "UPDATE simple_tactic_scheduling SET fresh_turns=?1 WHERE review_saved=1",
            [FRESH_TURNS],
        )?;
        assert!(matches!(
            crate::queue_store::maintenance_order(&db, now)?,
            crate::queue_store::MaintenanceOrder::Preparing
        ));
        let writer = Writer::start(db, None)?;
        let (_shutdown, stop) = tokio::sync::watch::channel(false);
        let _handoff = tactic_worker_socket::start(&path, writer.clone(), stop)?;
        let reader = db::Database::read(&path)?;
        let request = |message| {
            let socket = wire::socket_path(&path);
            async move {
                let mut stream = UnixStream::connect(socket).await?;
                wire::send(&mut stream, &message).await?;
                Ok::<Value, anyhow::Error>(wire::read(&mut stream).await?)
            }
        };
        let next = || async {
            let offer = request(wire::Request::NextShared).await?;
            let work: Work = serde_json::from_value(offer["work"].clone())?;
            let evidence = if let Some(root) = offer["root"].as_str() {
                serde_json::to_value(evaluated(root))?
            } else {
                offer["evidence"].clone()
            };
            Ok::<_, anyhow::Error>((work, evidence))
        };
        let submit = |work, evidence| request(wire::Request::Submit { work, evidence, followups: vec![] });
        let defer = |work| request(wire::Request::Retry { work, error: Failure::Busy });

        let (archive, evidence) = next().await?;
        assert_eq!(archive.game, "archive-study-1");
        assert_eq!(submit(archive.clone(), evidence).await?["status"], "queue_deferred");
        assert_eq!(next().await?.0.token, archive.token);
        assert_eq!(defer(archive).await?["status"], "ok");

        let (fresh_review, evidence) = next().await?;
        assert_eq!(fresh_review.game, "fresh-review");
        assert!(matches!(fresh_review.kind, FindingKind::Simple { cursor: 0, .. }));
        assert_eq!(submit(fresh_review.clone(), evidence.clone()).await?["status"], "ok");
        assert_eq!(submit(fresh_review, evidence).await?["status"], "ok");

        let (fresh_study, evidence) = next().await?;
        assert_eq!(fresh_study.game, "fresh-study-1");
        assert_eq!(submit(fresh_study.clone(), evidence).await?["status"], "queue_deferred");
        assert_eq!(defer(fresh_study).await?["status"], "ok");

        let mut review_saved = false;
        let mut archive_review_served = false;
        for _ in 0..(2 * finding.legal.len() + 12) {
            let (work, evidence) = next().await?;
            let game = work.game.as_str();
            let reply = submit(work.clone(), evidence).await?;
            if reply["status"] == "queue_deferred" {
                assert_eq!(defer(work).await?["status"], "ok");
            } else {
                assert_eq!(reply["status"], "ok", "{reply}");
                archive_review_served |= game == "archive-review";
                review_saved = games::missed_tactics::material_verdict_revision(&reader, "fresh-review", 0)? > 0;
                if review_saved {
                    break;
                }
            }
        }
        assert!(archive_review_served, "The review phase must honor the archive quantum");
        assert!(review_saved, "Games must review a new position under held Queue");
        let movement: String = reader.query_row(
            "SELECT movement FROM missed_game_tactics WHERE game_id='fresh-review' AND ply=0",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(movement, "a1a5");
        assert_eq!(reader.query_row("SELECT count(*) FROM tactics", [], |row| row.get::<_, usize>(0))?, 0);

        writer.foreground(move |db| {
            while !crate::queue_store::seed_batch(db)? {}
            crate::daily_store::prepare_test_day(db, now)
        }).await?;
        let (study, evidence) = next().await?;
        assert_eq!(evidence["status"], "terminal");
        assert_ne!(study.game, "archive-review");
        let accepted = submit(study, evidence).await?;
        assert_eq!(accepted, json!({"status":"ok","outcome":"published"}));
        Ok(())
    }

    #[test]
    fn games_review_is_independent_and_retained_publishers_use_accepted_verdicts() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("simplest.sqlite3");
        let mut writer = db::Database::init(&path)?;
        let pgn = "[White \"Learner\"]\n[Black \"Opponent\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"4k3/2q5/1B2n3/7r/6N1/8/8/4R1K1 w - - 0 1\"]\n\n1. Kf1 1/2-1/2";
        let archived = games::archive_game(chess::parse_pgn(pgn, false, 1)?.remove(0)?, "Learner")?;
        let games::Acceptance::Added(game) = games::accept_game(&writer, &archived)? else {
            panic!("fixture game is new");
        };
        let fen = "4k3/2q5/1B2n3/7r/6N1/8/8/4R1K1 w - - 0 1";
        let board = chess::position(fen)?;
        let legal = chess::legal(&board);
        let deadline = Instant::now() + Duration::from_secs(5);
        let finding = SimpleFinding {
            exchange: None,
            ply: 0,
            position: chess::position_id(&board),
            fen: fen.into(),
            played: "g1f1".into(),
            legal,
            captures: vec!["b6c7".into()],
            forks: forks::roots(&board, deadline)?,
            lines: line_tactics::roots(&board, line_tactics::Family::Pin, deadline)?,
        };
        let fork = finding
            .forks
            .iter()
            .find(|root| root.movement == "g4f6")
            .context("The position has a real fork competitor")?;
        let pin = finding
            .lines
            .iter()
            .find(|root| root.movement == "b6c7")
            .context("The position has a legal pin capture")?;
        assert!(
            line_tactics::prove(&board, pin, deadline)?
                .context("Proved pin")?
                .payoff
                .forced_plies
                < forks::payoff(&board, fork, deadline)?
                    .context("Proved fork")?
                    .forced_plies
        );
        let tx = writer.transaction()?;
        assert_eq!(record(&tx, 1, &game, &finding, false)?, 1);
        tx.commit()?;
        let mut replay = None;
        loop {
            let next = offer(&writer, 0, CollectionAdmission::RecentAndArchive)?;
            let work: Work = serde_json::from_value(next["work"].clone())?;
            let evidence = if let Some(root) = next["root"].as_str() {
                Evidence::Evaluated {
                    engine: "fixture".into(),
                    depth: DEPTH,
                    lines: scores(&board, &[("g4f6", 400), ("b6c7", 370)])
                        .into_iter()
                        .filter(|line| line.first_move == root)
                        .collect(),
                }
            } else {
                Evidence::Terminal
            };
            let prepared = prepare(&writer, &work, &evidence, &[], deadline)?;
            let reviewed = matches!(prepared, Prepared::Review(_));
            let tx = writer.transaction()?;
            apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?;
            tx.commit()?;
            if reviewed {
                break;
            }
            if replay.is_none() {
                replay = Some((work, evidence));
                drop(writer);
                writer = db::Database::init(&path)?;
                let (old, evidence) = replay.as_ref().unwrap();
                assert!(matches!(
                    prepare(&writer, old, evidence, &[], deadline)?,
                    Prepared::Replay(_)
                ));
            }
        }
        let dataset = db::dataset(&writer)?;
        let mut reader = db::Database::read(&path)?;
        reader.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name: "metadata" | "games" | "missed_game_tactics" | "game_review_exercise",
                ..
            }
            | AuthAction::Select
            | AuthAction::Function { .. }
            | AuthAction::Transaction { .. } => Authorization::Allow,
            _ => Authorization::Deny,
        }));
        let page = games::missed_tactics::browse(
            &mut reader,
            serde_json::from_value(json!({"dataset":dataset}))?,
        )?;
        let page = serde_json::to_value(page)?;
        assert_eq!(page["rows"].as_array().unwrap().len(), 1);
        assert!(page["rows"][0].get("exercise").is_none());
        let next = offer(&writer, 0, CollectionAdmission::RecentAndArchive)?;
        let work: Work = serde_json::from_value(next["work"].clone())?;
        let prepared = prepare(&writer, &work, &Evidence::Terminal, &[], deadline)?;
        assert!(matches!(prepared, Prepared::Finish(None)));
        let tx = writer.transaction()?;
        apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?;
        tx.commit()?;
        assert_eq!(
            writer.query_row("SELECT count(*) FROM tactics", [], |row| row
                .get::<_, usize>(0))?,
            0
        );

        // A saved predecessor lane may deliver a different answer after the new verdict.
        let tx = writer.transaction()?;
        let legacy = crate::scanner::LineFinding {
            ply: 0,
            position: finding.position.clone(),
            fen: fen.into(),
            played: finding.played.clone(),
            roots: finding.lines,
        };
        super::super::record_line(&tx, "pin", 1, &game, &legacy)?;
        tx.commit()?;
        let legacy_work =
            super::super::next(&writer, 0)?.context("Expected retained line offer")?;
        let legacy_evidence = super::super::test_support::fixture_evidence(&legacy_work, "b6c7")?;
        assert_eq!(
            super::super::submit(&mut writer, &legacy_work, &legacy_evidence, deadline)?,
            "kept"
        );
        assert_eq!(
            writer.query_row("SELECT count(*) FROM tactics", [], |row| row
                .get::<_, usize>(0))?,
            0
        );
        let tx = writer.transaction()?;
        games::record_capture(
            &tx,
            &game,
            crate::scanner::CAPTURE_V1,
            &crate::scanner::CaptureFinding {
                ply: 0,
                position: finding.position.clone(),
                fen: fen.into(),
                played: finding.played.clone(),
                captures: vec!["b6c7".into()],
            },
        )?;
        super::super::record_fork(
            &tx,
            super::super::ForkFinding {
                game: &game,
                ply: 0,
                detector_version: 1,
                position: &finding.position,
                played: &finding.played,
                fen,
                roots: &finding.forks,
            },
        )?;
        tx.commit()?;

        for kind in [FindingKind::Capture, FindingKind::Fork] {
            let (table, root) = match kind {
                FindingKind::Capture => ("capture_qualification", "b6c7"),
                FindingKind::Fork => ("fork_findings", "g4f6"),
                _ => unreachable!(),
            };
            let work = super::super::next(&writer, 0)?.context("Saved predecessor offer")?;
            assert_eq!(work.kind, kind);
            let evidence = super::super::test_support::fixture_evidence(&work, root)?;
            writer.flush_prepared_statement_cache();
            writer.authorizer(Some(move |context: AuthContext<'_>| match context.action {
                AuthAction::Read { table_name: "simple_game_tactic_work", .. } => Authorization::Deny,
                AuthAction::Insert { .. } | AuthAction::Delete { .. } => Authorization::Deny,
                AuthAction::Update { table_name, .. }
                    if table_name != table
                        && table_name != "capture_status"
                        && table_name != "fork_status" =>
                {
                    Authorization::Deny
                }
                _ => Authorization::Allow,
            }));
            // The former publication gate must fail under this exact policy.
            let old_gate = writer.query_row(
                "SELECT EXISTS(SELECT 1 FROM simple_game_tactic_work
                 WHERE game_id=?1 AND ply=?2 AND outcome IS NOT NULL)",
                params![game, 0],
                |row| row.get::<_, bool>(0),
            );
            assert!(old_gate.is_err(), "the predecessor read must be denied");
            assert_eq!(
                super::super::submit(&mut writer, &work, &evidence, deadline)?,
                "kept",
            );
            let saved: (String, Option<String>) = writer.query_row(
                &format!("SELECT outcome,evidence FROM {table} WHERE game_id=?1 AND ply=0"),
                [&game],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(
                saved,
                ("kept".into(), Some(serde_json::to_string(&evidence)?))
            );
            let before = writer.total_changes();
            assert_eq!(
                super::super::submit(&mut writer, &work, &evidence, deadline)?,
                "kept",
            );
            assert_eq!(writer.total_changes(), before);
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "retained_mate_tests.rs"]
mod retained_mate_tests;

/// Games review finishes when the verdict is saved. Study work can continue afterward.
pub(crate) fn review_pending(db: &Connection) -> Result<bool> {
    pending_heads(
        db,
        &[
            ("review_ready", "review_saved=0 AND cursor=0"),
            ("review_continuation", "review_saved=0 AND cursor>0"),
        ],
        PendingScope::Review,
    )
}

pub(crate) fn archive_shared_pending(db: &Connection) -> Result<bool> {
    pending_heads(
        db,
        &[
            ("review_ready", "archive=1 AND review_saved=0 AND cursor=0"),
            ("review_continuation", "archive=1 AND review_saved=0 AND cursor>0"),
            ("study_ready", "archive=1 AND review_saved=1"),
        ],
        PendingScope::Archive,
    )
}
