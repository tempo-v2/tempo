//! Finite conversion of settled predecessor reviews. No worker is resumed.
//! The verified move records a root comparison, not a tactical payoff.
use super::*;
use crate::{
    capture_publication::{retained_opportunity, safe_answers},
    chess::{forks, line_tactics},
    tactic_qualification::{self, Decision, Evidence},
};

// Require all accepted comparisons to name the same move. Chess derives
// the family from that move. A later Games verdict, even empty, wins.
const RECEIPTS: &str = "
WITH receipts(game_id,ply,fen,position_id,played,detector,roots,best,evidence,answers,revised,group_only) AS (
 SELECT game_id,ply,fen,position_id,played_move,detector,roots,verified_move,NULL,NULL,0,0
 FROM line_tactic_findings NOT INDEXED
 WHERE detector_version=1 AND detector IN ('discovery','pin','skewer')
   AND learner_mate=0 AND verified_move IS NOT NULL
   AND ((outcome='played_best' AND verified_move=played_move)
        OR outcome='kept' OR (outcome='published' AND verified_move<>played_move))
 UNION ALL
 SELECT f.game_id,f.ply,f.fen,f.position_id,f.played_move,'fork',f.roots,f.verified_move,
        CASE WHEN octet_length(f.evidence)<=65536 THEN f.evidence END,NULL,0,0
 FROM fork_findings f LEFT JOIN fork_payoff_recheck r USING(game_id,ply)
 WHERE f.detector_version=1 AND f.learner_mate=0 AND coalesce(r.learner_mate,0)=0
   AND f.verified_move IS NOT NULL
   AND ((f.outcome='played_best' AND f.verified_move=f.played_move)
        OR f.outcome='kept' OR (f.outcome='published' AND f.verified_move<>f.played_move))
 UNION ALL
 SELECT q.game_id,q.ply,coalesce(m.fen,a.fen),m.position_id,m.played_move,'capture',m.captures,NULL,
        CASE WHEN octet_length(q.evidence)<=65536 THEN q.evidence END,q.accepted_answers,
        coalesce(r.outcome IN ('revised','published'),0),q.outcome='equivalent'
 FROM capture_qualification q JOIN missed_captures m USING(game_id,ply,detector_version)
 LEFT JOIN archived_capture_positions a USING(game_id,ply,detector_version)
 LEFT JOIN capture_answer_recheck r USING(game_id,ply)
 WHERE q.detector_version=1 AND q.policy_version=1 AND q.outcome IS NOT NULL
   AND r.outcome IS NOT 'mate_precedence'
   AND (q.outcome IN ('kept','published','narrowed') OR r.outcome IN ('revised','published')
        OR (q.outcome='equivalent' AND r.outcome='kept'))
)
SELECT * FROM receipts r
 WHERE NOT EXISTS(SELECT 1 FROM trend_fact WHERE game=r.game_id AND ply=r.ply)
   AND NOT EXISTS(SELECT 1 FROM game_material_review_verdicts WHERE game_id=r.game_id AND ply=r.ply)
   AND NOT EXISTS(SELECT 1 FROM game_mate_findings WHERE game_id=r.game_id AND ply=r.ply)
   AND NOT EXISTS(SELECT 1 FROM game_material_mate_facts
        WHERE game_id=r.game_id AND ply=r.ply AND fen=r.fen AND played=r.played)
 ORDER BY game_id,ply";

struct Receipt {
    game: String,
    ply: usize,
    fen: Option<String>,
    position: String,
    played: String,
    detector: String,
    roots: String,
    best: Option<String>,
    evidence: Option<String>,
    answers: Option<String>,
    revised: bool,
    group_only: bool,
}

impl Receipt {
    fn verified_move(
        &self,
        board: &Chess,
        played: &str,
        deadline: Instant,
    ) -> Result<Option<String>> {
        ensure!(
            self.fen.as_deref() == Some(chess::fen(board).as_str())
                && self.position == chess::position_id(board)
                && self.played == played
        );
        let best = match self.detector.as_str() {
            "capture" => {
                let captures: Vec<String> = serde_json::from_str(&self.roots)?;
                let evidence = self.frame(board)?;
                let (decision, answers) =
                    tactic_qualification::qualify_capture(board, &captures, played, &evidence)?;
                // A recheck can keep an absent or superseded lesson. Only the
                // validated frame can distinguish a newly proved group from
                // the original rejection in that case.
                if self.group_only && !self.revised && answers.is_none() {
                    return Ok(None);
                }
                let best = if self.revised || self.answers.is_some() || answers.is_some() {
                    let answers = answers.context("Missing verified capture answers")?;
                    if !safe_answers(board, &answers, deadline)? {
                        return Ok(None);
                    }
                    if let Some(saved) = &self.answers {
                        ensure!(serde_json::from_str::<Vec<String>>(saved)? == answers);
                    }
                    answers
                        .into_iter()
                        .next()
                        .context("Empty capture answers")?
                } else {
                    let Decision::Unique(best) = decision else {
                        anyhow::bail!("Missing unique capture")
                    };
                    best.to_owned()
                };
                ensure!(best != played && captures.contains(&best));
                best
            }
            "fork" => {
                let roots: Vec<forks::ForkRoot> = serde_json::from_str(&self.roots)?;
                let moves = roots.iter().map(|r| r.movement.clone()).collect::<Vec<_>>();
                let evidence = self.frame(board)?;
                let Decision::Unique(best) =
                    tactic_qualification::qualify(board, &moves, &evidence)?
                else {
                    anyhow::bail!("Missing unique fork")
                };
                ensure!(Some(best) == self.best.as_deref());
                let root = roots
                    .into_iter()
                    .find(|r| r.movement == best)
                    .context("Missing fork")?;
                forks::verified_targets(board, &root)?;
                best.to_owned()
            }
            detector => {
                // The line worker intentionally compacted its scores after
                // committing the unique root and typed candidate set.
                let best = self.best.as_deref().context("Missing line move")?;
                let roots: Vec<line_tactics::Root> = serde_json::from_str(&self.roots)?;
                ensure!(
                    roots.iter().any(|r| r.movement == best)
                        && roots.iter().all(|r| Detector::Line(r.kind.family())
                            .tactic()
                            .is_some_and(|t| t.key == detector))
                );
                best.to_owned()
            }
        };
        Ok(Some(best))
    }

    fn frame(&self, board: &Chess) -> Result<Evidence> {
        let evidence: Evidence =
            serde_json::from_str(self.evidence.as_deref().context("Missing comparison")?)?;
        ensure!(
            matches!(&evidence,Evidence::Evaluated{lines,..} if !game_mates::scored_mate(board,lines))
        );
        Ok(evidence)
    }
}

fn restore(tx: &Transaction<'_>, receipts: &[Receipt], deadline: Instant) -> Result<()> {
    let game = &receipts[0].game;
    let ply = receipts[0].ply;
    let Some((board, played)) = source(tx, game, ply)? else {
        return games::trends::incomplete(tx, game);
    };
    let mut best = None;
    for receipt in receipts {
        match receipt.verified_move(&board, &played, deadline) {
            Ok(None) => continue,
            Ok(Some(m)) if best.as_ref().is_none_or(|other| other == &m) => best = Some(m),
            _ => return defer_material(tx, game, ply),
        }
    }
    let Some(best) = best else { return Ok(()) };
    if chess::parse_move(&board, &best).is_err() {
        return defer_material(tx, game, ply);
    }
    if let Some(motif) = retained_opportunity(&board, &best, deadline)? {
        let outcome = if played == best { "found" } else { "missed" };
        games::trends::record(
            tx,
            game,
            ply,
            0,
            &played,
            Some((motif.label(), outcome, &best)),
        )?;
    }
    Ok(())
}

pub(super) fn import(tx: &Transaction<'_>, deadline: Instant) -> Result<()> {
    archived(tx, deadline)?;
    let mut statement = tx.prepare(RECEIPTS)?;
    let mut group: Vec<Receipt> = Vec::new();
    for row in statement.query_map([], |r| {
        Ok(Receipt {
            game: r.get(0)?,
            ply: r.get(1)?,
            fen: r.get(2)?,
            position: r.get(3)?,
            played: r.get(4)?,
            detector: r.get(5)?,
            roots: r.get(6)?,
            best: r.get(7)?,
            evidence: r.get(8)?,
            answers: r.get(9)?,
            revised: r.get(10)?,
            group_only: r.get(11)?,
        })
    })? {
        check(deadline)?;
        let row = row?;
        if group
            .first()
            .is_some_and(|p| p.game != row.game || p.ply != row.ply)
        {
            restore(tx, &group, deadline)?;
            group.clear();
        }
        group.push(row);
    }
    if !group.is_empty() {
        restore(tx, &group, deadline)?;
    }
    Ok(())
}

// Reconciliation could archive an accepted, scored Games demonstration
// when a different practice route replaced its optional exercise link.
fn archived(tx: &Transaction<'_>, deadline: Instant) -> Result<()> {
    let mut statement = tx.prepare(
        "SELECT a.game_id,a.ply,a.played,a.movement,a.motif,a.continuation
         FROM archived_review_only_game_tactics a
         JOIN game_material_review_verdicts v USING(game_id,ply,revision)
         WHERE a.mate=0 AND a.revision=1 AND a.best_cp-a.played_cp>?1
         AND a.chosen_cp IS NOT NULL AND a.best_cp-a.chosen_cp BETWEEN 0 AND ?1
         AND NOT EXISTS(SELECT 1 FROM trend_fact WHERE game=a.game_id AND ply=a.ply)",
    )?;
    let mut rows = statement.query([tactic_qualification::EQUIVALENT_CP])?;
    while let Some(row) = rows.next()? {
        check(deadline)?;
        let game: String = row.get(0)?;
        let ply = row.get(1)?;
        let Some((board, played)) = source(tx, &game, ply)? else {
            games::trends::incomplete(tx, &game)?;
            continue;
        };
        if game_mates::has_accepted_mate(tx, &game, ply)?
            || game_mates::has_material_mate(tx, &game, ply, &chess::fen(&board), &played)?
        {
            continue;
        }
        let best: String = row.get(3)?;
        let motif = games::trends::family(&row.get::<_, String>(4)?);
        let moves =
            serde_json::from_str::<Vec<String>>(&row.get::<_, String>(5)?).unwrap_or_default();
        if row.get::<_, String>(2)? != played
            || best == played
            || moves.first() != Some(&best)
            || matches!(motif, "Mate" | "Unclassified")
            || chess::validate_solver_route(chess::Route {
                fen: chess::fen(&board),
                moves: moves.clone(),
            })
            .is_err()
            || chess::mates::has_short_mate(&board, deadline)?
            || !tactic_qualification::material::safe_material_route(&board, &moves, &[], deadline)?
        {
            defer_material(tx, &game, ply)?;
            continue;
        }
        games::trends::record(tx, &game, ply, 1, &played, Some((motif, "missed", &best)))?;
    }
    Ok(())
}
