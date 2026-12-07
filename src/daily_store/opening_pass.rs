//! Queue preparation for taking eligible work along one authored route.
use super::{Day, order::Entry};
use crate::{chess, daily_store::Preparing};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension, params, types::ValueRef};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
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
    review_slot: bool,
}

struct Eligibility {
    member: Member,
    waiting: i64,
}

impl Member {
    pub(super) fn anchor(&self, entry: &Entry) -> bool {
        self.card == entry.card
            && self.schedule == entry.schedule
            && self.availability == entry.availability
            && self.pending_after == entry.pending_after
            && self.pending_accepted_at == entry.pending_accepted_at
            && self.obligation == entry.obligation
    }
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
                },
                waiting: r.get(6)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

/// Only the background planner evaluates prerequisite identities. Read the
/// addressed introduction slot from the same snapshot as its waiting count.
fn planner_parents(
    db: &Connection,
    day: &Day,
    card: &str,
    remaining: &mut usize,
) -> Result<Vec<String>> {
    let mut query = db.prepare_cached(
        "SELECT CASE WHEN octet_length(parents)<=?4 THEN parents END
         FROM daily_new WHERE day=?1 AND generation=?2 AND card_id=?3 AND committed=0",
    )?;
    let mut rows = query.query((&day.key, day.opening_head, card, *remaining))?;
    let row = rows.next()?.ok_or(Preparing)?;
    let ValueRef::Text(parents) = row.get_ref(0)? else {
        return Err(Preparing.into());
    };
    ensure!(parents.len() <= *remaining, Preparing);
    *remaining -= parents.len();
    serde_json::from_slice(parents).map_err(|_| Preparing.into())
}

pub(super) async fn prepare(
    db: &Connection,
    day: &Day,
    focus: Option<&super::focus::Scope>,
    entries: &mut [Entry],
    selected: i64,
    remaining: &mut usize,
    deadline: Instant,
    quantum: &super::Quantum,
) -> Result<()> {
    let mut scopes = BTreeMap::<(String, String), Vec<usize>>::new();
    let mut scope = db.prepare_cached(
        "SELECT repertoire_id,color FROM active_cards WHERE id=?1 AND kind='opening'",
    )?;
    for (index, entry) in entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.kind == "opening")
    {
        let identity = scope
            .query_row([&entry.card], |r| {
                Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?))
            })
            .optional()?;
        if let Some((Some(repertoire), color)) = identity {
            scopes.entry((repertoire, color)).or_default().push(index);
        }
    }
    let ranks: HashMap<_, _> = entries
        .iter()
        .enumerate()
        .map(|(rank, entry)| (entry.card.clone(), rank))
        .collect();
    let introductions =
        day.opening_limit != 0 && !day.opening_paused && day.openings_ready(&super::clock(db)?);
    for ((repertoire, color), anchors) in scopes {
        let best = prepare_scope(
            db,
            day,
            entries,
            &ranks,
            &anchors,
            focus,
            &repertoire,
            &color,
            selected,
            introductions,
            remaining,
            deadline,
            quantum,
        ).await?;
        for (index, pass) in best {
            entries[index].opening_pass = Some(pass.data);
        }
    }
    ensure!(
        entries
            .iter()
            .all(|entry| entry.kind != "opening" || entry.opening_pass.is_some()),
        Preparing
    );
    #[cfg(test)]
    if focus.is_some() && !entries.is_empty() {
        super::delay_grouped_focus_for_test(quantum).await;
    }
    Ok(())
}

struct Candidate {
    data: String,
    priority: Vec<usize>,
    line: String,
}

async fn prepare_scope(
    db: &Connection,
    day: &Day,
    entries: &[Entry],
    ranks: &HashMap<String, usize>,
    anchors: &[usize],
    focus: Option<&super::focus::Scope>,
    repertoire: &str,
    color: &str,
    selected: i64,
    introductions: bool,
    remaining: &mut usize,
    deadline: Instant,
    quantum: &super::Quantum,
) -> Result<HashMap<usize, Candidate>> {
    let focus_request = if focus.is_some() {
        Some(super::focus::active_request(db, &day.key)?.ok_or(Preparing)?)
    } else {
        None
    };
    let exact_line = focus.and_then(|scope| scope.line.as_deref());
    let mut best = HashMap::<usize, Candidate>::new();
    let anchor_ids: HashSet<_> = anchors.iter().map(|&i| entries[i].card.as_str()).collect();
    let mut reply = db.prepare_cached(
        "SELECT c.id,EXISTS(SELECT 1 FROM learning WHERE card_id=c.id),
             CASE WHEN octet_length(c.answers)<=?4 THEN c.answers END
         FROM active_opening_position c
         WHERE (c.repertoire_id,c.color,c.position_id)=(?1,?2,?3)",
    )?;
    let mut after = String::new();
    loop {
        quantum.checkpoint().await;
        ensure!(Instant::now() < deadline, Preparing);
        let page = crate::opening_catalog::daily_reads::routes_after(
            db, repertoire, color, &after, exact_line, *remaining,
        )?;
        if page.is_empty() {
            break;
        }
        for row in page {
            quantum.checkpoint().await;
            let line = row.line;
            after = line.clone();
            let raw = row.route.ok_or(Preparing)?;
            ensure!(raw.len() <= *remaining, Preparing);
            *remaining -= raw.len();
            let version = chess::id(&[&raw]);
            let route: chess::Route = serde_json::from_str(&raw).map_err(|_| Preparing)?;
            let start_at = row.start_at;
        let mut occurrences = Vec::new();
        let mut seen = HashSet::new();
        let mut learned_context = HashSet::new();
        ensure!(route.moves.len() <= chess::MAX_PLIES, Preparing);
        let mut board = chess::position(&route.fen)?;
        for (ply, token) in route.moves.iter().enumerate() {
            quantum.checkpoint().await;
            ensure!(Instant::now() < deadline, Preparing);
            let movement = chess::parse_move(&board, token)?;
            if chess::color_name(board.turn()) == color {
                let position = chess::position_id(&board);
                let mut replies = reply.query((repertoire, color, &position, (*remaining).min(MAX_ANSWER_BYTES)))?;
                if let Some(row) = replies.next()? {
                    let ValueRef::Text(answers) = row.get_ref(2)? else {
                        return Err(Preparing.into());
                    };
                    ensure!(answers.len() <= *remaining, Preparing);
                    *remaining -= answers.len();
                    let answers: Vec<String> = serde_json::from_slice(answers).map_err(|_| Preparing)?;
                    if answers.contains(&chess::uci(movement)) {
                        let card: String = row.get(0)?;
                        let learned = row.get(1)?;
                        let authored = if ply >= start_at {
                            true
                        } else {
                            // Match complete canonical move tokens from the same root.
                            // A matching position reached by another path is insufficient.
                            crate::catalog::published_authorizes_prefix(
                                db, repertoire, color, &route.fen, &route.moves[..=ply],
                            )?
                        };
                        if authored
                            && !seen.contains(&card)
                            && crate::opening_catalog::daily_reads::issued_position_available(
                                db, &card, &position, color,
                            )?
                            && legal_alternatives(&board, &answers, deadline, quantum).await?
                        {
                            seen.insert(card.clone());
                            occurrences.push((ply, card, learned));
                        } else if !authored && learned {
                            learned_context.insert(card);
                        }
                    }
                }
            }
            board.play_unchecked(movement);
        }
        if !occurrences
            .iter()
            .any(|(_, card, _)| anchor_ids.contains(card.as_str()))
        {
            continue;
        }
        let mut work = Vec::with_capacity(occurrences.len());
        for (ply, card, learned) in occurrences {
            quantum.checkpoint().await;
            let eligible =
                eligible(db, day, &card, ply, introductions, focus_request.as_deref())?.filter(
                    |work| {
                        focus.is_none()
                            || work.member.introduction
                            || work.member.pending_after.is_some()
                    },
                );
            let parents = if eligible
                .as_ref()
                .is_some_and(|work| work.waiting > 0 && work.member.pending_after.is_none())
            {
                planner_parents(db, day, &card, remaining)?
            } else {
                Vec::new()
            };
            work.push((card, learned, eligible, parents));
        }
        for (card, _, _, _) in &work {
            quantum.checkpoint().await;
            let Some(&index) = ranks.get(card) else {
                continue;
            };
            if !anchor_ids.contains(card.as_str()) {
                continue;
            }
            let anchor = &entries[index];
            let selected = selected.saturating_add(index as i64);
            // Queue can shorten spacing for a lone exhausted anchor. It keeps
            // that selection as one card rather than extending the exception.
            let exhausted_repeat = anchor.pending_after.is_some_and(|after| after > selected);
            let mut introduced: HashSet<_> = learned_context.iter().collect();
            let mut members = Vec::new();
            for (card, learned, work, parents) in &work {
                quantum.checkpoint().await;
                if *learned {
                    introduced.insert(card);
                }
                // When this entry reaches the head, earlier entries have
                // already been issued. Their captured work cannot be reused.
                if ranks.get(card).is_some_and(|rank| *rank < index) {
                    continue;
                }
                if let Some(work) = work
                    && (work.member.anchor(anchor)
                        || !exhausted_repeat
                            && work.member.pending_after.map_or_else(
                                || {
                                    work.waiting == 0
                                        || parents.iter().all(|p| introduced.contains(p))
                                },
                                |after| after <= selected.saturating_add(members.len() as i64),
                            ))
                {
                    introduced.insert(card);
                    members.push(work.member.clone());
                }
            }
            if !members.iter().any(|m| m.anchor(anchor)) {
                continue;
            }
            let mut priority: Vec<_> = members
                .iter()
                .map(|m| ranks.get(&m.card).copied().unwrap_or(usize::MAX))
                .collect();
            priority.sort_unstable();
            if best.get(&index).is_none_or(|old| {
                priority.len() > old.priority.len()
                    || priority.len() == old.priority.len()
                        && (&priority, &line) < (&old.priority, &old.line)
            }) {
                let mut route = route.clone();
                route
                    .moves
                    .truncate(members.last().expect("grouped targets").ply + 1);
                let balances = if focus.is_some() {
                    vec![None; members.len()]
                } else {
                    projected_balances(&day.key, anchor, &members)
                };
                let data = serde_json::to_string(&Pass {
                    line: line.clone(),
                    version: version.clone(),
                    route,
                    members,
                    balances,
                    focus: focus_request.clone(),
                    exhausted_focus_repeat: focus.is_some() && exhausted_repeat,
                })?;
                if let Some(old) = best.get(&index) {
                    *remaining += old.data.len();
                }
                ensure!(
                    data.len() <= MAX_PASS_BYTES && data.len() <= *remaining,
                    Preparing
                );
                *remaining -= data.len();
                best.insert(
                    index,
                    Candidate {
                        data,
                        priority,
                        line: line.clone(),
                    },
                );
            }
        }
        }
        if exact_line.is_some() {
            break;
        }
    }
    Ok(best)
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

fn projected_balances(day: &str, anchor: &Entry, members: &[Member]) -> Vec<Option<i64>> {
    use crate::daily_plan::{Group, mix};
    let (mut balance, mut reviews, mut introductions) = anchor.mix_before.unwrap_or_default();
    members
        .iter()
        .map(|member| {
            if member.pending_after.is_some() {
                reviews = (reviews - i64::from(member.review_slot)).max(0);
                introductions = (introductions - i64::from(member.introduction)).max(0);
                return None;
            }
            let group = if member.introduction {
                Group::Introduction
            } else {
                Group::Review
            };
            let (preferred, updated) = mix(day, balance, reviews, introductions);
            balance = if group == preferred { updated } else { 0 };
            match group {
                Group::Introduction => introductions = (introductions - 1).max(0),
                Group::Review => reviews = (reviews - 1).max(0),
            }
            Some(balance)
        })
        .collect()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planner_prerequisites_are_metered_and_recover_on_the_same_slot() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = crate::db::Database::init(&dir.path().join("planner-prerequisites.sqlite3"))?;
        crate::catalog::save_opening(
            &db,
            &crate::catalog::OpeningInput {
                name: "Opening".into(),
                color: "white".into(),
                route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 *")?.main,
                start_at: 0,
            },
            None,
        )?;
        let now = chrono::Utc::now().timestamp();
        while !crate::queue_store::seed_batch(&mut db)? {}
        super::super::prepare_test_day(&mut db, now)?;
        let day = super::super::day(&db, &super::super::day_at(now)?)?.unwrap();
        let (card, encoded, waiting): (String, String, i64) = db.query_row(
            "SELECT n.card_id,n.parents,n.waiting FROM daily_new n JOIN cards c ON c.id=n.card_id
             WHERE n.day=?1 AND n.generation=?2 AND c.answers=json_array('g1f3')",
            (&day.key, day.opening_head),
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(waiting, 1);
        let e4: String = db.query_row(
            "SELECT id FROM active_cards WHERE answers=json_array('e2e4')",
            [],
            |row| row.get(0),
        )?;
        let mut remaining = encoded.len() - 1;
        assert!(
            planner_parents(&db, &day, &card, &mut remaining)
                .unwrap_err()
                .is::<Preparing>()
        );
        assert_eq!(remaining, encoded.len() - 1);

        let mut remaining = encoded.len();
        assert_eq!(planner_parents(&db, &day, &card, &mut remaining)?, [e4]);
        assert_eq!(remaining, 0);
        Ok(())
    }
}
