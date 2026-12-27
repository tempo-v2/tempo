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

/// The importer verifies the source archive and position identity. Validate
/// the exact legal score set here, before the worker can depend on the frame.
fn reusable(
    finding: &SimpleFinding,
    engine: &str,
    scores: &str,
    variations: Option<&str>,
) -> Result<()> {
    ensure!(scores.len() < 32768 && variations.is_none_or(|v| v.len() <= 32768));
    let board = super::super::checked_position(&finding.fen, &finding.position, &finding.played)?;
    let mut lines: Vec<Root> = serde_json::from_str(scores)?;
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
    tactic_qualification::validated_roots(&board, &chess::legal(&board), DEPTH, &frame)?;

    let variations: std::collections::BTreeMap<String, Vec<String>> = variations
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_default();
    if let Some(exchange) = &finding.exchange {
        for candidate in &exchange.roots {
            let first = candidate.witness.first().context("Missing exchange root")?;
            ensure!(variations.contains_key(first), "Missing exchange variation");
        }
    }
    for (root, variation) in variations {
        ensure!(
            variation.len() <= chess::exchanges::MAX_PLIES + 2 && variation.first() == Some(&root)
        );
        let mut position = board.clone();
        for movement in variation {
            let parsed = chess::parse_move(&position, &movement)?;
            ensure!(chess::uci(parsed) == movement);
            position.play_unchecked(parsed);
        }
    }
    Ok(())
}

/// Return admitted positions and new root searches. An outstanding current
/// review already produces the observation. Settled reviews retain their
/// exact tokens, including at the same game and ply as this distinct work.
pub(crate) fn record_recheck(
    tx: &Transaction<'_>,
    game: &str,
    finding: &SimpleFinding,
    frame: Option<(&str, &str, Option<&str>)>,
) -> Result<(usize, usize)> {
    if crate::capture_publication::eligibility::material_excluded(tx, game)?
        || tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM simple_game_tactic_work
              WHERE game_id=?1 AND ply=?2 AND revision=?3 AND review_saved=0 AND outcome IS NULL)",
            params![game, finding.ply, SHARED_MATERIAL_VERSION],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Ok((0, 0));
    }
    let (engine, scores, variations, cursor) = match frame {
        Some((engine, scores, variations))
            if reusable(finding, engine, scores, variations).is_ok() =>
        {
            (Some(engine), scores, variations, finding.legal.len())
        }
        _ => (None, "[]", None, 0),
    };
    let changed = tx.execute(
        "INSERT INTO simple_game_tactic_work(game_id,ply,revision,position_id,played,fen,candidates,legal,
                archive,engine,scores,exchange_variations,cursor)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,1,?9,?10,?11,?12)
         ON CONFLICT(game_id,ply,revision) DO NOTHING",
        params![game, finding.ply, RECHECK_SLOT, finding.position, finding.played, finding.fen,
                encode_candidates(tx, finding)?, serde_json::to_string(&finding.legal)?,
                engine, scores, variations, cursor],
    )?;
    Ok((changed, changed * (finding.legal.len() - cursor)))
}

/// Copy only addressed evidence for an unproved played alternative, before
/// advancing the ordinary review cursor. Failure leaves coverage incomplete.
/// The review never waits for this worker to score another defense.
pub(super) fn defer_exchange(tx: &Transaction<'_>, id: i64) -> Result<()> {
    tx.execute_batch("SAVEPOINT defer_exchange")?;
    if let Err(error)=tx.execute(
        "INSERT INTO simple_game_tactic_work(game_id,ply,revision,position_id,played,fen,candidates,legal,
            archive,engine,scores,exchange_variations,cursor,exchange_progress)
         SELECT game_id,ply,?2,position_id,played,fen,candidates,legal,
            1,engine,scores,exchange_variations,cursor,exchange_progress
         FROM simple_game_tactic_work WHERE id=?1 AND revision=?3 AND outcome IS NULL AND review_saved=0
         ON CONFLICT(game_id,ply,revision) DO NOTHING",
        params![id,RECHECK_SLOT,SHARED_MATERIAL_VERSION],
    ) {
        tx.execute_batch("ROLLBACK TO defer_exchange")?;
        eprintln!("Tactical alternative remains unverified: {error}");
    }
    tx.execute_batch("RELEASE defer_exchange")?;
    Ok(())
}
