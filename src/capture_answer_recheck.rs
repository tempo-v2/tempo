//! Finite policy recheck of committed missed-capture findings.
use super::{
    Candidate, Evidence, GameTacticQualification, InvalidEvidence, PreparedMaterial, PublicationPermit, catalog,
    checked_position, chess, game_mates, games, params,
    publish_capture_feedback, scores_report_mate, supersede_fork_recheck,
    tactic_qualification,
};
use crate::{
    db::{CAPTURE_ANSWER_SCHEMA, Database},
    queue_store,
    writer::Unavailable,
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{Value, json};
use std::time::Instant;

pub(super) fn available(db: &Connection) -> Result<bool> {
    Ok(Database::version(db)? >= CAPTURE_ANSWER_SCHEMA)
}

pub(super) fn state(db: &Connection, game: &str, ply: usize) -> Result<Option<Option<String>>> {
    if !available(db)? {
        return Ok(None);
    }
    Ok(db
        .query_row(
            "SELECT outcome FROM capture_answer_recheck WHERE game_id=?1 AND ply=?2",
            params![game, ply],
            |row| row.get(0),
        )
        .optional()?)
}

#[cfg(test)]
fn reports_mate(db: &Connection, game: &str, ply: usize) -> Result<bool> {
    if !available(db)? {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM capture_answer_recheck
          WHERE game_id=?1 AND ply=?2 AND outcome='mate_precedence')",
        params![game, ply],
        |row| row.get(0),
    )?)
}

pub(crate) enum RecheckDecision {
    Answers(Vec<String>, Option<games::trends::Motif>),
    Unchanged,
    LearnerMate,
}

pub(super) fn saved_evidence(db: &Connection, candidate: &Candidate) -> Result<Option<Evidence>> {
    if !candidate.capture_answer_recheck {
        return Ok(None);
    }
    let encoded: Option<String> = db
        .query_row(
            "SELECT evidence FROM capture_qualification WHERE game_id=?1 AND ply=?2
         AND octet_length(evidence)<=65536",
            params![candidate.work.game, candidate.work.ply],
            |row| row.get(0),
        )
        .optional()?;
    let Some(evidence) = encoded.and_then(|value| serde_json::from_str(&value).ok()) else {
        return Ok(None);
    };
    let board = checked_position(&candidate.work.fen, &candidate.position, &candidate.played)?;
    let legal = chess::legal(&board);
    Ok(
        tactic_qualification::validated_roots(&board, &legal, candidate.work.depth, &evidence)
            .is_ok()
            .then_some(evidence),
    )
}

pub(super) fn prepare(
    db: &Connection,
    candidate: &Candidate,
    evidence: &Evidence,
    deadline: Instant,
) -> Result<Option<PreparedMaterial>> {
    let board = checked_position(&candidate.work.fen, &candidate.position, &candidate.played)?;
    let saved = saved_evidence(db, candidate)?;
    if let Some(saved) = &saved {
        ensure!(
            serde_json::to_vec(saved)? == serde_json::to_vec(evidence)?,
            InvalidEvidence(anyhow::anyhow!("Saved capture evidence changed"))
        );
    }
    let (_, answers) = tactic_qualification::qualify_capture(
        &board,
        &candidate.roots,
        &candidate.played,
        evidence,
    )
    .map_err(InvalidEvidence)?;
    let learner_mate = scores_report_mate(&board, evidence)
        || ((saved.is_none() || answers.is_some())
            && chess::mates::prove(&board, deadline)
                .map_err(|_| Unavailable)?
                .is_some());
    let decision = if learner_mate {
        RecheckDecision::LearnerMate
    } else if catalog::material_verdict_revision(db, &candidate.work.game, candidate.work.ply)? > 0 {
        return Ok(super::replaced_capture(&board, answers.as_deref(), deadline));
    } else {
        match answers {
            Some(answers) if super::safe_answers(&board, &answers, deadline)? => {
                let opportunity = answers.first()
                    .and_then(|root| super::optional_opportunity(&board, root, deadline));
                RecheckDecision::Answers(answers, opportunity)
            }
            _ => RecheckDecision::Unchanged,
        }
    };
    Ok(Some(PreparedMaterial::CaptureAnswerRecheck(decision)))
}

pub(super) fn apply(
    tx: &Transaction<'_>,
    candidate: &Candidate,
    evidence: &Evidence,
    decision: &RecheckDecision,
    permit: PublicationPermit,
) -> Result<String> {
    let before = tx.total_changes();
    let work = &candidate.work;
    let (outcome, withdrawn, mate_evidence) = match decision {
        RecheckDecision::LearnerMate => (
            "mate_precedence",
            apply_learner_mate(tx, candidate, permit)?,
            Some(serde_json::to_string(evidence)?),
        ),
        RecheckDecision::Answers(answers, _) => (
            match game_mates::material_claim(tx, &work.game, work.ply)? {
                game_mates::MaterialClaim::AwaitingMateAudit
                | game_mates::MaterialClaim::AwaitingCapture => {
                    return Err(super::PendingMateAudit.into());
                }
                game_mates::MaterialClaim::Open => {
                    if game_mates::has_material_mate(tx, &work.game, work.ply, &work.fen, &candidate.played)? {
                        "kept"
                    } else {
                        apply_qualified(tx, candidate, evidence, answers, permit)?
                    }
                }
                _ => "kept",
            },
            false,
            None,
        ),
        RecheckDecision::Unchanged => ("kept", false, None),
    };
    tx.execute(
        "UPDATE capture_answer_recheck SET outcome=?3,withdrawn=?4,mate_evidence=?5,last_error=NULL
         WHERE game_id=?1 AND ply=?2 AND outcome IS NULL",
        params![work.game, work.ply, outcome, withdrawn, mate_evidence],
    )?;
    ensure!(
        tx.total_changes() - before <= catalog::ONLINE_WRITE_LIMIT as u64,
        "Capture answer recheck exceeds its transaction row budget"
    );
    Ok(outcome.to_owned())
}

fn apply_learner_mate(
    tx: &Transaction<'_>,
    candidate: &Candidate,
    permit: PublicationPermit,
) -> Result<bool> {
    const WITHDRAWAL_WRITES: usize = 16;
    let work = &candidate.work;
    let claim = game_mates::material_claim(tx, &work.game, work.ply)?;
    if claim == game_mates::MaterialClaim::Held {
        return Ok(false);
    }
    let target = catalog::retained_capture_recheck_target(tx, &work.game, work.ply)?;
    let mut withdrawn = false;
    if let Some(target) = target {
        if !target.retired || claim != game_mates::MaterialClaim::Open {
            let budget = catalog::ONLINE_WRITE_LIMIT - WITHDRAWAL_WRITES;
            let cancellation = queue_store::cancellation_write_cost(tx, &target.card, budget)?;
            ensure!(cancellation <= budget, Unavailable);
            if !target.retired
                || (cancellation != 0 && queue_store::cancel_changes_order(tx, &target.card)?)
            {
                permit.require()?;
            }
            if !target.retired {
                withdrawn = catalog::withdraw_game_material_at(tx, &work.game, work.ply)?;
            }
            if cancellation != 0 {
                queue_store::cancel(tx, &target.card)?;
            }
        }
        if claim != game_mates::MaterialClaim::Open {
            game_mates::settle_material_audit(tx, &target.card, "withdrawn")?;
        }
    }
    supersede_fork_recheck(tx, &work.game, work.ply)?;
    Ok(withdrawn)
}

fn apply_qualified(
    tx: &Transaction<'_>,
    candidate: &Candidate,
    evidence: &Evidence,
    answers: &[String],
    permit: PublicationPermit,
) -> Result<&'static str> {
    let work = &candidate.work;
    let target = catalog::retained_capture_recheck_target(tx, &work.game, work.ply)?;
    let predecessor_equivalent: bool = tx.query_row(
        "SELECT outcome='equivalent' FROM capture_qualification WHERE game_id=?1 AND ply=?2",
        params![work.game, work.ply],
        |row| row.get(0),
    )?;
    match &target {
        Some(target) if target.fork => return Ok("kept"),
        Some(target)
            if target.retired
                && !predecessor_equivalent
                && !game_mates::material_audit_withdrew(tx, &target.card)? =>
        {
            return Ok("kept");
        }
        None if !predecessor_equivalent => return Ok("kept"),
        _ => {}
    }

    let reactivating = target.as_ref().is_some_and(|target| target.retired);
    if !reactivating
        && matches!(
            catalog::capture_queue_impact(tx, &work.game, work.ply, Some(answers))?,
            catalog::CaptureQueueImpact::None
        )
    {
        return Ok("kept");
    }
    permit.require()?;
    let outcome = catalog::qualify_game_tactic(
        tx,
        &work.game,
        work.ply,
        &work.fen,
        &candidate.played,
        Some(answers),
    )?;
    let card = chess::id(&["game-puzzle-v1", &work.game, &work.ply.to_string()]);
    let reactivated = if let Some(target) = target.filter(|target| target.retired) {
        catalog::release_retained_game_tactic(tx, &target.card)?;
        true
    } else {
        false
    };
    let label = match outcome {
        GameTacticQualification::Published => "published",
        GameTacticQualification::Revised | GameTacticQualification::Narrowed => "revised",
        GameTacticQualification::Kept if reactivated => "revised",
        GameTacticQualification::Kept => return Ok("kept"),
        _ => anyhow::bail!("Unexpected missed-capture recheck settlement"),
    };
    publish_capture_feedback(tx, &card, &work.fen, answers, &candidate.played, evidence)?;
    catalog::publish_game_puzzle_day(tx, &card, games::archived_source_day(tx, &work.game)?)?;
    Ok(label)
}

pub(super) fn status(db: &Connection) -> Result<Option<Value>> {
    if !available(db)? {
        return Ok(None);
    }
    Ok(Some(db.query_row(
        "SELECT unresolved,kept,revised,published,mate_precedence,withdrawn FROM capture_answer_recheck_status WHERE singleton=1",
        [],
        |row| Ok(json!({
            "unresolved":row.get::<_,u64>(0)?,
            "kept":row.get::<_,u64>(1)?,
            "revised":row.get::<_,u64>(2)?,
            "published":row.get::<_,u64>(3)?,
            "mate_precedence":row.get::<_,u64>(4)?,
            "withdrawn":row.get::<_,u64>(5)?,
        })),
    )?))
}

#[cfg(test)]
#[path = "capture_answer_recheck_tests.rs"]
mod tests;
