//! A backfill receives a separate addressed worker receipt. An ordinary
//! review and its accepted teaching effects are never reopened by analytics.
use super::*;
use crate::scanner::SHARED_MATERIAL_VERSION;

/// Reserved alongside the collection address. It is never a verdict revision.
pub(super) const RECHECK_SLOT: i64 = COLLECTION_SLOT - 1;

impl Occurrence {
    pub(super) fn recheck(&self) -> bool {
        !self.collection && self.revision == RECHECK_SLOT
    }

    pub(super) fn current_material(&self) -> bool {
        self.revision == SHARED_MATERIAL_VERSION || self.recheck()
    }
}

type VariationMap = std::collections::BTreeMap<String, Vec<String>>;

fn valid_variation(board: &Chess, root: &str, variation: &[String]) -> bool {
    if variation.len() > chess::exchanges::MAX_PLIES + 2
        || !variation.first().is_some_and(|first| first == root)
    {
        return false;
    }
    let mut position = board.clone();
    for movement in variation {
        let Ok(parsed) = chess::parse_move(&position, movement) else {
            return false;
        };
        if chess::uci(parsed) != *movement {
            return false;
        }
        position.play_unchecked(parsed);
    }
    true
}

/// A saved line for another root cannot establish what was played. Keep
/// independent witnesses even if one optional line is malformed.
pub(super) fn variations(board: &Chess, raw: Option<&str>, played: &str) -> Result<VariationMap> {
    let entries: std::collections::BTreeMap<String, Value> = raw
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_default();
    let mut variations = VariationMap::new();
    for (root, entry) in entries {
        let Ok(line) = serde_json::from_value::<Vec<String>>(entry) else {
            continue;
        };
        if root != played || valid_variation(board, &root, &line) {
            variations.insert(root, line);
        }
    }
    Ok(variations)
}

/// The importer verifies the source archive and position identity. Validate
/// the exact legal score set or a single worker's accepted prefix. Scores
/// outside the prefix never authorize a completed result.
fn reusable(
    finding: &SimpleFinding,
    engine: &str,
    scores: &str,
    variations: Option<&str>,
) -> Result<Vec<String>> {
    ensure!(scores.len() < 32768 && variations.is_none_or(|v| v.len() <= 32768));
    let board = super::super::checked_position(&finding.fen, &finding.position, &finding.played)?;
    let mut lines: Vec<Root> = serde_json::from_str(scores)?;
    let mut legal = chess::legal(&board);
    legal.sort_unstable();
    let mut expected = finding.legal.clone();
    expected.sort_unstable();
    ensure!(expected == legal, "Changed legal root set");
    let scored = lines.len();
    ensure!(
        scored <= legal.len() && !engine.trim().is_empty(),
        "Invalid recovered score frame"
    );
    if scored < legal.len() {
        // The worker appends each restricted search before moving its cursor.
        // Check this order before sorting scores for qualification validation.
        ensure!(
            finding.legal == legal
                && lines
                    .iter()
                    .zip(&legal)
                    .all(|(line, root)| &line.first_move == root),
            "Invalid recovered root prefix"
        );
    }
    let side = if board.turn() == Color::White {
        Side::White
    } else {
        Side::Black
    };
    lines.sort_unstable_by_key(|root| std::cmp::Reverse(root.score.order(side)));
    let frame = Evidence::Evaluated {
        depth: DEPTH,
        engine: engine.into(),
        lines,
    };
    tactic_qualification::validated_roots(&board, &legal[..scored], DEPTH, &frame)?;

    let variations: std::collections::BTreeMap<String, Vec<String>> = variations
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_default();
    let mut missing = legal[scored..].to_vec();
    if let Some(exchange) = &finding.exchange {
        for candidate in &exchange.roots {
            let first = candidate.witness.first().context("Missing exchange root")?;
            ensure!(finding.legal.contains(first), "Illegal exchange root");
            if !variations.contains_key(first) && !missing.contains(first) {
                missing.push(first.clone());
            }
        }
    }
    for (root, variation) in variations {
        ensure!(
            legal[..scored].contains(&root),
            "Variation without a scored root"
        );
        ensure!(valid_variation(&board, &root, &variation));
    }
    Ok(missing)
}

// SQLite requires the literal partial-index predicate at statement preparation.
// Keep these status-only indexes separate from scheduling and activity, where
// analytics must remain visible. Collection receipts retain their own slot.
const _: () = assert!(RECHECK_SLOT == 9223372036854775806);
pub(crate) const RECHECK_INSTALL: &str = "
CREATE INDEX IF NOT EXISTS simple_status_review_ready
 ON simple_game_tactic_work(archive,retry_at,id)
 WHERE revision<>9223372036854775806 AND cutoff_excluded=0 AND outcome IS NULL AND review_saved=0 AND cursor=0;
CREATE INDEX IF NOT EXISTS simple_status_review_continuation
 ON simple_game_tactic_work(archive,retry_at,id)
 WHERE revision<>9223372036854775806 AND cutoff_excluded=0 AND outcome IS NULL AND review_saved=0 AND cursor>0;
CREATE INDEX IF NOT EXISTS simple_status_study_ready
 ON simple_game_tactic_work(archive,retry_at,id)
 WHERE revision<>9223372036854775806 AND cutoff_excluded=0 AND outcome IS NULL AND review_saved=1;
CREATE INDEX IF NOT EXISTS simple_status_hidden_scope
 ON simple_game_tactic_work(game_id,id)
 WHERE revision<>9223372036854775806 AND cutoff_excluded=1 AND outcome IS NULL;
CREATE INDEX IF NOT EXISTS simple_status_cutoff_game_work
 ON simple_game_tactic_work(game_id,id) WHERE revision<>9223372036854775806;

CREATE TABLE IF NOT EXISTS trend_recheck_stage (
    game TEXT NOT NULL REFERENCES games(id) ON DELETE CASCADE,
    ply INTEGER NOT NULL CHECK(ply BETWEEN 0 AND 1023),
    position_id TEXT NOT NULL, played TEXT NOT NULL, fen TEXT NOT NULL,
    candidates TEXT NOT NULL CHECK(length(candidates)<65536),
    legal TEXT NOT NULL CHECK(length(legal)<=2048),
    engine TEXT, scores TEXT NOT NULL CHECK(length(scores)<32768),
    exchange_variations TEXT CHECK(length(exchange_variations)<=32768),
    exchange_progress TEXT CHECK(octet_length(exchange_progress)<=131072),
    cursor INTEGER NOT NULL CHECK(cursor BETWEEN 0 AND 258),
    PRIMARY KEY(game,ply)
) STRICT, WITHOUT ROWID;";

fn available(
    tx: &Transaction<'_>,
    game: &str,
    ply: usize,
    fen: &str,
    played: &str,
) -> Result<bool> {
    if crate::capture_publication::eligibility::material_excluded(tx, game)?
        || game_mates::has_accepted_mate(tx, game, ply)?
        || game_mates::has_material_mate(tx, game, ply, fen, played)?
    {
        return Ok(false);
    }
    Ok(!tx.prepare("SELECT 1 FROM simple_game_tactic_work
        WHERE game_id=?1 AND ply=?2 AND (revision=?3 OR (revision=?4 AND review_saved=0 AND outcome IS NULL))")?
        .exists(params![game,ply,RECHECK_SLOT,SHARED_MATERIAL_VERSION])?)
}

type Frame<'a> = (&'a str, &'a str, Option<&'a str>);

/// The stopped migration may add rows only to new staging storage. Prefer
/// compatible live evidence, then the verified backup, then fresh roots.
pub(crate) fn stage_recheck(
    tx: &Transaction<'_>,
    game: &str,
    finding: &SimpleFinding,
    live: Option<Frame<'_>>,
    prior: Option<Frame<'_>>,
) -> Result<(usize, usize)> {
    if !available(tx, game, finding.ply, &finding.fen, &finding.played)? {
        return Ok((0, 0));
    }
    let mut selected: Option<(Frame<'_>, Vec<String>)> = None;
    for frame @ (engine, scores, variations) in live.into_iter().chain(prior) {
        let Ok(missing) = reusable(finding, engine, scores, variations) else {
            continue;
        };
        if missing.is_empty() {
            selected = Some((frame, missing));
            break;
        }
        if selected
            .as_ref()
            .is_none_or(|(_, prior)| missing.len() < prior.len())
        {
            selected = Some((frame, missing));
        }
    }
    let mut legal = finding.legal.clone();
    let retained;
    let (engine, scores, variations, cursor) = match selected {
        Some(((engine, scores, variations), missing)) if !missing.is_empty() => {
            // Unsearched roots and restricted scores without exchange
            // variations are the only gaps. Partition the new receipt's order
            // before issuance, preserving order within each partition.
            legal.sort_by_key(|root| missing.contains(root));
            let cursor = legal.len() - missing.len();
            let mut prefix: Vec<Root> = serde_json::from_str(scores)?;
            prefix.retain(|line| !missing.contains(&line.first_move));
            prefix.sort_by_key(|line| legal.iter().position(|root| root == &line.first_move));
            ensure!(
                prefix.len() == cursor
                    && prefix
                        .iter()
                        .zip(&legal)
                        .all(|(line, root)| &line.first_move == root),
                "Mismatched recovered score prefix"
            );
            retained = serde_json::to_string(&prefix)?;
            (Some(engine), retained.as_str(), variations, cursor)
        }
        Some(((engine, scores, variations), _)) => (Some(engine), scores, variations, legal.len()),
        None => (None, "[]", None, 0),
    };
    let changed = tx.execute(
        "INSERT INTO trend_recheck_stage(game,ply,position_id,played,fen,candidates,legal,
                engine,scores,exchange_variations,cursor)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
         ON CONFLICT(game,ply) DO NOTHING",
        params![
            game,
            finding.ply,
            finding.position,
            finding.played,
            finding.fen,
            encode_candidates(tx, finding)?,
            serde_json::to_string(&legal)?,
            engine,
            scores,
            variations,
            cursor
        ],
    )?;
    Ok((changed, changed * (finding.legal.len() - cursor)))
}

pub(crate) fn rechecks_pending(db: &Connection) -> Result<bool> {
    if db::Database::version(db)? < 119 {
        return Ok(false);
    }
    Ok(db
        .prepare("SELECT 1 FROM trend_recheck_stage LIMIT 1")?
        .exists([])?)
}

/// The receipt and removal of its staged row commit in one writer turn.
/// Eligibility can have changed between the stopped migration and this turn.
pub(crate) fn admit_rechecks(tx: &Transaction<'_>) -> Result<tempo_activity_wire::QueueAdmissions> {
    let mut admissions = tempo_activity_wire::QueueAdmissions::default();
    if db::Database::version(tx)? < 119 {
        return Ok(admissions);
    }
    let addresses = tx
        .prepare(
            "SELECT game,ply,json_array_length(legal)-cursor,fen,played
        FROM trend_recheck_stage ORDER BY game,ply LIMIT 8",
        )?
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, usize>(1)?,
                row.get::<_, u64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (game, ply, searches, fen, played) in addresses {
        if available(tx, &game, ply, &fen, &played)?
            && !games::trends::settled(tx, &game, ply, SHARED_MATERIAL_VERSION)?
        {
            let changed = tx.execute(
                "INSERT INTO simple_game_tactic_work(game_id,ply,revision,position_id,played,fen,candidates,legal,
                archive,engine,scores,exchange_variations,cursor,exchange_progress)
                SELECT game,ply,?3,position_id,played,fen,candidates,legal,
                1,engine,scores,exchange_variations,cursor,exchange_progress FROM trend_recheck_stage WHERE game=?1 AND ply=?2
                ON CONFLICT(game_id,ply,revision) DO NOTHING",
                params![game,ply,RECHECK_SLOT],
            )?;
            ensure!(changed == 1, "Tactical recheck was not admitted");
            admissions.searches += searches;
        }
        tx.execute(
            "DELETE FROM trend_recheck_stage WHERE game=?1 AND ply=?2",
            params![game, ply],
        )?;
    }
    Ok(admissions)
}

/// Exchange evidence belongs to one immutable addressed score generation.
/// A clean primary capture may skip the exchange check entirely. If its
/// alternative witness cannot be read, preserve all other validated scores
/// and let the paced worker reacquire only that played variation.
pub(super) struct Variations {
    token: String,
    kind: FindingKind,
    evidence: EvidenceSource,
}

enum EvidenceSource {
    Saved(String),
    RetryPlayed {
        variations: String,
        legal: String,
        scores: String,
        cursor: usize,
    },
}

impl Variations {
    pub(super) fn prepared(
        work: &Work,
        lines: &[Root],
        variations: &VariationMap,
        required: Option<&str>,
    ) -> Result<Self> {
        let raw = serde_json::to_string(variations)?;
        let Some(played) = required.filter(|played| !variations.contains_key(*played)) else {
            return Ok(Self {
                token: work.token.clone(),
                kind: work.kind,
                evidence: EvidenceSource::Saved(raw),
            });
        };
        let mut retained: Vec<_> = lines.iter().filter(|r| r.first_move != played).collect();
        retained.sort_unstable_by(|a, b| a.first_move.cmp(&b.first_move));
        let mut legal: Vec<_> = retained.iter().map(|r| r.first_move.as_str()).collect();
        legal.push(played);
        Ok(Self {
            token: work.token.clone(),
            kind: work.kind,
            evidence: EvidenceSource::RetryPlayed {
                variations: raw,
                legal: serde_json::to_string(&legal)?,
                scores: serde_json::to_string(&retained)?,
                cursor: retained.len(),
            },
        })
    }
}

/// Retain checked defenses and a complete or partial frame before the ordinary
/// review marker is written. Missing roots normally use paced admission. A
/// complete frame can immediately proceed to the separate proof receipt.
/// Either destination can recover from an unavailable write to the other.
/// Count only searches admitted now. The paced worker counts staged work.
pub(super) fn defer_alternative(
    tx: &Transaction<'_>,
    id: i64,
    work: &Work,
    variations: Option<&Variations>,
) -> Result<u64> {
    let (saved, legal, scores, cursor) = if let Some(variations) = variations {
        ensure!(
            variations.token == work.token && variations.kind == work.kind,
            StaleWork
        );
        match &variations.evidence {
            EvidenceSource::Saved(raw) => (Some(raw), None, None, None),
            EvidenceSource::RetryPlayed {
                variations,
                legal,
                scores,
                cursor,
            } => (Some(variations), Some(legal), Some(scores), Some(*cursor)),
        }
    } else {
        (None, None, None, None)
    };
    let stage = || -> Result<u64> {
        let staged = tx.execute(
            "INSERT OR REPLACE INTO trend_recheck_stage(game,ply,position_id,played,fen,candidates,
                legal,engine,scores,exchange_variations,cursor,exchange_progress)
             SELECT game_id,ply,position_id,played,fen,candidates,
                coalesce(?3,legal),engine,coalesce(?4,scores),?5,coalesce(?6,cursor),exchange_progress
             FROM simple_game_tactic_work WHERE id=?1 AND revision=?2 AND outcome IS NULL AND review_saved=0",
            params![id, SHARED_MATERIAL_VERSION, legal, scores, saved, cursor],
        )?;
        ensure!(staged == 1, "Tactical alternative was not staged");
        Ok(0)
    };
    let admit = || -> Result<u64> {
        let inserted = tx.execute(
            "INSERT INTO simple_game_tactic_work(game_id,ply,revision,position_id,played,fen,candidates,legal,
                archive,engine,scores,exchange_variations,cursor,exchange_progress)
             SELECT game_id,ply,?7,position_id,played,fen,candidates,coalesce(?3,legal),
                1,engine,coalesce(?4,scores),?5,coalesce(?6,cursor),exchange_progress
             FROM simple_game_tactic_work WHERE id=?1 AND revision=?2 AND outcome IS NULL AND review_saved=0
             ON CONFLICT(game_id,ply,revision) DO NOTHING",
            params![id, SHARED_MATERIAL_VERSION, legal, scores, saved, cursor, RECHECK_SLOT],
        )?;
        if inserted == 0 {
            ensure!(tx.prepare("SELECT 1 FROM simple_game_tactic_work WHERE game_id=?1 AND ply=?2 AND revision=?3")?
                .exists(params![work.game, work.ply, RECHECK_SLOT])?, "Tactical alternative was not admitted");
        }
        Ok(u64::from(inserted != 0 && cursor.is_some()))
    };
    tx.execute_batch("SAVEPOINT defer_alternative")?;
    let staged_first = cursor.is_some();
    let first = if staged_first { stage() } else { admit() };
    let searches = match first {
        Ok(searches) => searches,
        Err(error) => {
            tx.execute_batch("ROLLBACK TO defer_alternative")?;
            let retry = if staged_first { admit() } else { stage() };
            retry
                .with_context(|| format!("Could not retain tactical alternative after {error:#}"))?
        }
    };
    tx.execute_batch("RELEASE defer_alternative")?;
    Ok(searches)
}
