//! Queue preparation for taking eligible work along one authored route.
use super::{Day, order::Entry};
use crate::{catalog, chess, daily_store::Preparing};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    time::Instant,
};

const MAX_PASS_BYTES: usize = 262144;
// One board has at most 64 pieces and a single piece has at most 27
// destinations (including promotion alternatives and castling). A compact
// JSON array of every distinct legal UCI move fits within this limit.
pub(super) const MAX_ANSWER_BYTES: usize = 16 * 1024;

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Pass {
    pub line: String,
    pub version: String,
    pub route: chess::Route,
    pub members: Vec<Member>,
    pub balances: Vec<Option<i64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exhausted_focus_repeat: bool,
}

impl Pass {
    pub(crate) fn retain_first(&mut self, card: &str) -> Result<()> {
        let first = self.members.first().filter(|member| member.card == card).ok_or(Preparing)?;
        self.route.moves.truncate(first.ply + 1);
        self.members.truncate(1);
        self.balances.truncate(1);
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Member {
    pub ply: usize,
    pub card: String,
    pub schedule: i64,
    pub availability: i64,
    pub pending_after: Option<i64>,
    pub pending_accepted_at: Option<i64>,
    pub obligation: Option<i64>,
    pub introduction: bool,
    pub(super) review_slot: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) game: Option<super::game_openings::Work>,
}

impl Member {
    pub(crate) fn matches(&self, entry: &Entry) -> bool {
        entry.kind == "opening"
            && self.card == entry.card
            && self.schedule == entry.schedule
            && self.availability == entry.availability
            && self.pending_after == entry.pending_after
            && self.pending_accepted_at == entry.pending_accepted_at
            && self.obligation == entry.obligation
    }
}

struct Eligibility {
    member: Member,
    waiting: i64,
}

/// Read only the selected day's addressed work identities. A pending row takes
/// precedence over fresh work for the same card.
fn eligible(
    db: &Connection,
    day: &Day,
    card: &str,
    ply: usize,
    introductions: bool,
    focus_request: Option<&str>,
) -> Result<Option<Eligibility>> {
    db.query_row(
        "SELECT p.schedule_version,p.availability_version,q.available_after,q.accepted_at,q.obligation,
             n.card_id IS NOT NULL,coalesce(n.waiting,0),d.card_id IS NOT NULL
         FROM prepared_queue p
         LEFT JOIN queue_pending q ON q.card_id=p.card_id AND q.availability=p.availability_version
             AND (?6 IS NULL OR q.opening_focus=?6)
         LEFT JOIN daily_due d ON d.day=?1 AND d.generation=?2 AND d.card_id=p.card_id
             AND d.schedule_version=p.schedule_version
         LEFT JOIN daily_new n ON n.day=?1 AND n.generation=?3 AND n.card_id=p.card_id
             AND n.availability_version=p.availability_version AND n.committed=0
             AND p.due_at IS NULL AND ?4
         WHERE p.card_id=?5 AND p.kind='opening' AND p.active
             AND (q.card_id IS NOT NULL OR (p.reserved=0 AND (d.card_id IS NOT NULL OR n.card_id IS NOT NULL)))
             AND NOT EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=p.card_id
                 AND (h.until_day IS NULL OR h.until_day>?1))",
        params![day.key, day.due_head, day.opening_head, introductions, card, focus_request],
        |r| {
            Ok(Eligibility {
                member: Member {
                    ply,
                    card: card.to_owned(),
                    schedule: r.get(0)?,
                    availability: r.get(1)?,
                    pending_after: r.get(2)?,
                    pending_accepted_at: r.get(3)?,
                    obligation: r.get(4)?,
                    introduction: r.get(5)?,
                    review_slot: r.get(7)?,
                    game: None,
                },
                waiting: r.get(6)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

/// Prepare a single witness without optimizing how many other targets share it.
pub(super) async fn prepare_one(
    db: &Connection,
    day: &Day,
    focus: Option<&super::focus::Scope>,
    entry: &Entry,
    remaining: &mut usize,
    deadline: Instant,
    quantum: &super::Quantum,
) -> Result<Option<Pass>> {
    ensure!(*remaining >= MAX_ANSWER_BYTES, Preparing);
    let identity = db.query_row(
        "SELECT repertoire_id,color,position_id,CASE WHEN octet_length(answers)<=?2 THEN answers END
         FROM active_cards WHERE id=?1 AND kind='opening'",
        (&entry.card, MAX_ANSWER_BYTES),
        |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?,
            r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?)),
    ).optional()?;
    let Some((Some(repertoire), color, position, Some(answers))) = identity else {
        return Ok(None);
    };
    let charged = repertoire.len() + color.len() + position.len() + answers.len();
    *remaining = remaining.checked_sub(charged).ok_or(Preparing)?;
    let Ok(answers) = serde_json::from_str::<Vec<String>>(&answers) else {
        return Ok(None);
    };
    let focus_request = if focus.is_some() {
        Some(super::focus::active_request(db, &day.key)?.ok_or(Preparing)?)
    } else {
        None
    };
    if !crate::opening_catalog::daily_reads::issued_position_available(db, &entry.card, &position, &color)? {
        return Ok(None);
    }
    let mut after = String::new();
    loop {
        quantum.checkpoint().await;
        ensure!(Instant::now() < deadline, Preparing);
        let witnesses = crate::opening_catalog::daily_reads::study_routes(
            db, &entry.card, &repertoire, &color, focus.and_then(|scope| scope.line.as_deref()),
            &after, remaining,
        )?;
        for row in witnesses.routes {
            quantum.checkpoint().await;
            ensure!(Instant::now() < deadline, Preparing);
            let Some(raw) = row.route else { continue };
            let Ok(mut route) = serde_json::from_str::<chess::Route>(&raw) else { continue };
            if route.moves.len() > chess::MAX_PLIES {
                continue;
            }
            let Ok(mut board) = chess::position(&route.fen) else { continue };
            let mut target = None;
            for (ply, token) in route.moves.iter().enumerate() {
                quantum.checkpoint().await;
                ensure!(Instant::now() < deadline, Preparing);
                let Ok(movement) = chess::parse_move(&board, token) else { break };
                if chess::color_name(board.turn()) == color
                    && chess::position_id(&board) == position
                    && answers.contains(&chess::uci(movement))
                {
                    let authored = if ply >= row.start_at {
                        true
                    } else if focus.is_some_and(|scope| scope.line.is_some()) {
                        let mut proof = catalog::PrefixWitness::new(
                            &repertoire, &color, &route.fen, &route.moves[..=ply],
                        )?.ok_or(Preparing)?;
                        proof.resume(db, &async || {
                            quantum.checkpoint().await;
                            Instant::now() >= deadline
                        }).await?.ok_or(Preparing)?
                    } else {
                        focus.is_some() && catalog::published_authorizes_prefix(
                            db, &repertoire, &color, &route.fen, &route.moves[..=ply],
                        )?
                    };
                    if authored && legal_alternatives(&board, &answers, deadline, quantum).await? {
                        target = Some(ply);
                        break;
                    }
                }
                board.play_unchecked(movement);
            }
            if let Some(ply) = target {
                let introductions = day.opening_limit != 0 && !day.opening_paused;
                let work = eligible(db, day, &entry.card, ply, introductions, focus_request.as_deref())?
                    .ok_or(Preparing)?;
                ensure!(work.waiting == 0 && work.member.matches(entry), Preparing);
                route.moves.truncate(ply + 1);
                let witness = Pass {
                    line: row.line,
                    version: chess::id(&[&raw]),
                    route,
                    members: vec![work.member],
                    balances: vec![entry.balance],
                    focus: focus_request,
                    exhausted_focus_repeat: focus.is_some(),
                };
                let reserved = serde_json::to_vec(&witness)?.len() + 24;
                ensure!(reserved <= MAX_PASS_BYTES, Preparing);
                *remaining = remaining.checked_sub(reserved).ok_or(Preparing)?;
                return Ok(Some(witness));
            }
        }
        ensure!(!witnesses.budget_exhausted, Preparing);
        let Some(next) = witnesses.next else { break };
        after = next;
    }
    Ok(None)
}

/// A group joins already witnessed adjacent entries. Relative order and
/// the projected balance of each member match issuing those entries singly.
pub(super) fn attach(
    entries: &mut [Entry],
    mut witnesses: std::collections::HashMap<String, Pass>,
    first_selected: i64,
    remaining: &mut usize,
) -> Result<()> {
    for index in 0..entries.len() {
        if entries[index].kind != "opening" || entries[index].opening_pass.is_some() {
            continue;
        }
        let mut pass = witnesses.remove(&entries[index].card).ok_or(Preparing)?;
        pass.balances[0] = entries[index].balance;
        let next_selected = first_selected.saturating_add(index as i64);
        let shortened_repeat = entries[index].pending_after.is_some_and(|after| after > next_selected);
        pass.exhausted_focus_repeat &= shortened_repeat;
        let mut bytes = serde_json::to_string(&pass)?;
        let base = bytes.len();
        if !shortened_repeat {
            for (offset, next) in entries[index + 1..].iter().enumerate() {
                let Some(witness) = witnesses.get(&next.card) else {
                    break;
                };
                let member = &witness.members[0];
                if witness.line != pass.line || witness.version != pass.version
                    || member.ply <= pass.members.last().expect("primary witness").ply
                    || next.pending_after.is_some_and(|after| after > next_selected.saturating_add(offset as i64 + 1))
                {
                    break;
                }
                pass.members.push(member.clone());
                pass.balances.push(next.balance);
                pass.route = witness.route.clone();
                let grouped = serde_json::to_string(&pass)?;
                if grouped.len() > MAX_PASS_BYTES || grouped.len().saturating_sub(base) > *remaining {
                    break;
                }
                bytes = grouped;
            }
        }
        *remaining -= bytes.len().saturating_sub(base);
        entries[index].opening_pass = Some(bytes);
    }
    Ok(())
}

async fn legal_alternatives(
    board: &pgn_reader::shakmaty::Chess,
    answers: &[String],
    deadline: Instant,
    quantum: &super::Quantum,
) -> Result<bool> {
    let mut seen = HashSet::new();
    for chunk in answers.chunks(32) {
        quantum.checkpoint().await;
        ensure!(Instant::now() < deadline, Preparing);
        for answer in chunk {
            if seen.insert(answer.as_str())
                && !chess::parse_move(board, answer).is_ok_and(|movement| chess::uci(movement) == *answer)
            {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{daily_store, queue_store, review, study, study_store};
    use anyhow::Context;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use serde_json::json;

    #[test]
    fn planner_prerequisites_are_metered_and_recover_on_the_same_slot() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = crate::db::Database::init(&directory.path().join("prerequisites.sqlite3"))?;
        crate::catalog::save_opening(&db, &crate::catalog::OpeningInput {
            name: "Two opening targets".into(),
            color: "white".into(),
            route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 *")?.main,
            start_at: 0,
        }, None)?;
        let now = chrono::Utc::now().timestamp();
        let day = daily_store::day_at(now)?;
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, now)?;
        let child_slot = |db: &Connection| -> Result<(String, i64, i64)> {
            Ok(db.query_row(
                "SELECT n.card_id,n.ordinal,n.waiting FROM daily_new n JOIN cards c ON c.id=n.card_id
                 WHERE n.day=?1 AND n.committed=0 AND c.answers=json_array('g1f3')",
                [&day], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        };
        let (child, ordinal, waiting) = child_slot(&db)?;
        assert_eq!(waiting, 1);

        db.flush_prepared_statement_cache();
        db.authorizer(Some(|context: AuthContext| match context.action {
            AuthAction::Read { table_name: "daily_new", column_name: "parents" } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        db.execute("UPDATE study_order_state SET basis=NULL", [])?;
        daily_store::order::prepare_test(&mut db, now)?;
        let entry = daily_store::order::head(&db, &day)?.context("ready parent")?;
        let pass: Pass = serde_json::from_str(entry.opening_pass.as_deref().context("parent witness")?)?;
        assert_eq!(pass.members.len(), 1, "a waiting prerequisite cannot enter the group");
        assert_ne!(pass.members[0].card, child);
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);

        let active = review::next_at(&mut db, study::Next { after: None, dataset: None }, now)?
            .context("parent attempt")?;
        let view = serde_json::to_value(active)?;
        let command = |view: &serde_json::Value, action| serde_json::from_value(json!({
            "dataset": view["dataset"], "run": view["opening"]["run"],
            "revision": view["opening"]["revision"], "action": action,
        }));
        let accepted = review::opening_command_at(&mut db, command(&view, json!({"kind":"play","movement":"e2e4"}))?, now)?;
        assert_eq!(accepted["view"]["opening"]["feedback"]["rating"], "Good");
        assert_eq!(child_slot(&db)?, (child.clone(), ordinal, 0));
        review::opening_command_at(&mut db, command(&accepted["view"], json!({"kind":"leave"}))?, now)?;
        daily_store::order::prepare_test(&mut db, now)?;
        let next = review::next_at(&mut db, study::Next { after: None, dataset: None }, now)?
            .context("unlocked child")?;
        assert_eq!(study_store::test_attempt_card(&db, next.attempt)?, child);
        Ok(())
    }
}

pub(crate) fn member_current(
    db: &Connection,
    day: &str,
    member: &Member,
    focus: Option<&str>,
) -> Result<bool> {
    let Some(day) = super::day(db, day)? else {
        return Ok(false);
    };
    let introductions = day.opening_limit != 0 && !day.opening_paused;
    if member.pending_after.is_none() && member.introduction && introductions {
        ensure!(day.openings_ready(&super::clock(db)?), Preparing);
    }
    let Some(work) = eligible(db, &day, &member.card, member.ply, introductions, focus)? else {
        return Ok(false);
    };
    let current = &work.member;
    if current.schedule != member.schedule
        || current.availability != member.availability
        || current.pending_after != member.pending_after
        || current.pending_accepted_at != member.pending_accepted_at
        || current.obligation != member.obligation
        || member.pending_after.is_none() && current.introduction != member.introduction
    {
        return Ok(false);
    }
    if work.waiting > 0 {
        // The required worker may still be applying an accepted parent's
        // addressed unlock. Retry this Advance without accepting it yet.
        ensure!(
            super::pending_unlock(db, day.opening_head)?.is_none(),
            Preparing
        );
        return Ok(false);
    }
    Ok(true)
}
