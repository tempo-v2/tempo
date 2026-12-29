//! Queue preparation for taking eligible work along one authored route.
use super::{Day, order::Entry};
use crate::{
    catalog, chess, opening_retry,
    queue::Preparing,
    opening_catalog::{daily_reads, study_content},
};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    time::Instant,
};

const MAX_PASS_BYTES: usize = 262144;
pub(super) const MAX_GROUP_MEMBERS: usize = study_content::MAX_TARGETS;
pub(super) const MAX_GROUP_ROUTE_PROBES: usize = 32;
// One board has at most 64 pieces and a single piece has at most 27
// destinations (including promotion alternatives and castling). A compact
// JSON array of every distinct legal UCI move fits within this limit.
pub(super) const MAX_ANSWER_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Pass {
    pub line: String,
    pub version: String,
    pub route: chess::Route,
    pub members: Vec<Member>,
    pub balances: Vec<Option<i64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepared_digest: Option<String>,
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

pub(crate) struct Payload {
    pub pass: Pass,
    pub prepared: study_content::Prepared,
}

impl Payload {
    pub(crate) fn retain_first(&mut self, card: &str) -> Result<()> {
        self.pass.retain_first(card)?;
        self.prepared.retain_through(self.pass.members[0].ply)
    }

    pub(crate) fn encode(&self) -> Result<(String, String)> {
        let prepared = serde_json::to_string(&self.prepared)?;
        let mut pass = self.pass.clone();
        pass.prepared_digest = Some(chess::id(&["prepared-opening-content", &prepared]));
        let plan = serde_json::to_string(&pass)?;
        ensure!(plan.len() <= MAX_PASS_BYTES && prepared.len() <= study_content::MAX_BYTES, Preparing);
        Ok((plan, prepared))
    }

    pub(crate) fn decode(plan: &str, prepared: &str) -> Option<Self> {
        let pass: Pass = serde_json::from_str(plan).ok()?;
        let digest = chess::id(&["prepared-opening-content", prepared]);
        if pass.prepared_digest.as_deref() != Some(digest.as_str()) {
            return None;
        }
        Some(Self { pass, prepared: serde_json::from_str(prepared).ok()? })
    }
}

#[derive(Clone)]
pub(super) struct RouteContent {
    line: String,
    version: String,
    route: chess::Route,
    start_at: usize,
    checkpoint: Option<(usize, i64)>,
    repertoire: String,
    color: String,
    prepared: study_content::Prepared,
}

impl RouteContent {
    fn occurrence(&self, ply: usize) -> (&str, &str, &str) {
        let step = self.prepared.step(ply).expect("prepared route occurrence");
        (&self.route.fen, &step.prefix, &step.movement)
    }
}

#[derive(Clone)]
pub(super) struct Witness {
    pub(super) member: Member,
    content: RouteContent,
    focus: Option<String>,
}

impl Witness {
    pub(super) fn retry_anchor(&self) -> bool {
        self.content.checkpoint == self.member.opening_retry.map(|id| (self.member.ply, id))
            && self.content.checkpoint.is_some()
    }

    pub(super) fn blocked_suffix(&self) -> bool {
        self.content.checkpoint.is_some_and(|(ply, _)| self.member.ply >= ply)
            && !self.retry_anchor()
    }

    pub(super) fn into_single(self, balance: Option<i64>, selected: i64) -> Payload {
        let exhausted_focus_repeat = self.focus.is_some()
            && self.member.pending_after.is_some_and(|after| after > selected);
        let RouteContent { line, version, route, prepared, .. } = self.content;
        Payload {
            pass: Pass {
                line,
                version,
                route,
                members: vec![self.member],
                balances: vec![balance],
                prepared_digest: None,
                focus: self.focus,
                exhausted_focus_repeat,
            },
            prepared,
        }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opening_retry: Option<i64>,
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

    pub(super) fn remains_ready(&self, db: &Connection, day: &Day, focus: Option<&str>) -> Result<bool> {
        let introductions = day.opening_limit != 0 && !day.opening_paused;
        Ok(self.game.is_none() && self.pending_after.is_none()
            && eligible(db, day, &self.card, self.ply, introductions, focus)?.is_some_and(|work| {
                work.waiting == 0
                    && work.member.schedule == self.schedule
                    && work.member.availability == self.availability
                    && work.member.pending_after.is_none()
                    && work.member.introduction == self.introduction
                    && work.member.review_slot == self.review_slot
            }))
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
                    opening_retry: None,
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

#[derive(Debug)]
pub(super) struct WaitingForOpeningRetry;

impl std::fmt::Display for WaitingForOpeningRetry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the authored route is waiting for a missed move")
    }
}

impl std::error::Error for WaitingForOpeningRetry {}

/// Prepare a single witness without optimizing how many other targets share it.
pub(super) async fn prepare_one(
    db: &Connection,
    day: &Day,
    focus: Option<&super::focus::Scope>,
    entry: &Entry,
    remaining: &mut usize,
    deadline: Instant,
    quantum: &super::Quantum,
) -> Result<Option<Witness>> {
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
    let retry = match entry.opening_retry {
        Some(assessment) => Some(opening_retry::offer(db, assessment, &entry.card)?.ok_or(Preparing)?),
        None => None,
    };
    let exact = retry.as_ref().map(|miss| miss.route.line.as_str())
        .or_else(|| focus.and_then(|scope| scope.line.as_deref()));
    let mut recent = None;
    let mut waiting = false;
    let mut grouped_only = None;
    let mut after = String::new();
    loop {
        quantum.checkpoint().await;
        ensure!(Instant::now() < deadline, Preparing);
        let witnesses = daily_reads::study_routes(
            db, &entry.card, &repertoire, &color, exact,
            &after, daily_reads::STUDY_ROUTE_PAGE, remaining,
        )?;
        for row in witnesses.routes {
            quantum.checkpoint().await;
            ensure!(Instant::now() < deadline, Preparing);
            let Some(raw) = row.route else { continue };
            let version = chess::id(&[&raw]);
            if retry.as_ref().is_some_and(|miss| miss.route.version != version) {
                continue;
            }
            let checkpoint = opening_retry::for_route(db, &row.line, &version)?;
            if checkpoint.is_some() && recent.is_none() {
                recent = Some(opening_retry::recent(db)?);
            }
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
                    if let Some(miss) = &retry
                        && ply != miss.route.ply
                    {
                        board.play_unchecked(movement);
                        continue;
                    }
                    let authored = if ply >= row.start_at {
                        true
                    } else if retry.is_some() || focus.is_some_and(|scope| scope.line.is_some()) {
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
                // A blocked suffix may be prepared with its ready retry, but can
                // never be issued on its own while the exact obligation remains.
                if let Some(miss) = &checkpoint
                    && retry.is_none()
                    && (ply <= miss.route.ply || !opening_retry::ready(miss, recent.as_deref().unwrap_or_default()))
                {
                    waiting = true;
                    continue;
                }
                let introductions = day.opening_limit != 0 && !day.opening_paused;
                let member = if let Some(miss) = &retry {
                    ensure!(opening_retry::ready(miss, recent.as_deref().unwrap_or_default()), Preparing);
                    Member {
                        ply,
                        card: entry.card.clone(),
                        schedule: entry.schedule,
                        availability: entry.availability,
                        pending_after: entry.pending_after,
                        pending_accepted_at: entry.pending_accepted_at,
                        obligation: entry.obligation,
                        opening_retry: entry.opening_retry,
                        introduction: false,
                        review_slot: false,
                        game: None,
                    }
                } else {
                    let work = eligible(db, day, &entry.card, ply, introductions, focus_request.as_deref())?
                        .ok_or(Preparing)?;
                    ensure!(work.waiting == 0 && work.member.matches(entry), Preparing);
                    work.member
                };
                route.moves.truncate(ply + 1);
                let prepared = match study_content::prepare(
                    db, &repertoire, &color, &route, remaining, async || {
                        quantum.checkpoint().await;
                        ensure!(Instant::now() < deadline, Preparing);
                        Ok(())
                    },
                ).await {
                    Ok(prepared) if prepared.contains(ply, &entry.card) => prepared,
                    Ok(_) => continue,
                    Err(error) if error.is::<crate::catalog::RouteUnavailable>() => continue,
                    Err(error) => return Err(error),
                };
                let reserved = raw.len() + row.line.len() + entry.card.len() + 512;
                *remaining = remaining.checked_sub(reserved).ok_or(Preparing)?;
                let witness = Witness {
                    member,
                    content: RouteContent {
                        line: row.line,
                        version,
                        route,
                        start_at: row.start_at,
                        checkpoint: checkpoint.map(|miss| (miss.route.ply,miss.assessment)),
                        repertoire: repertoire.clone(),
                        color: color.clone(),
                        prepared,
                    },
                    focus: focus_request.clone(),
                };
                if witness.blocked_suffix() {
                    if grouped_only.is_none() {
                        grouped_only = Some(witness);
                    }
                    continue;
                }
                return Ok(Some(witness));
            }
        }
        ensure!(!witnesses.budget_exhausted, Preparing);
        let Some(next) = witnesses.next else { break };
        after = next;
    }
    if grouped_only.is_some() {
        return Ok(grouped_only);
    }
    ensure!(!waiting, WaitingForOpeningRetry);
    Ok(None)
}

/// Explore only routes addressed by this turn's already witnessed candidates.
/// Every admitted route is compiled once and reused across eligible anchors.
pub(super) async fn alternate_routes<'a>(
    db: &Connection,
    cards: impl Iterator<Item = &'a str>,
    witnesses: &HashMap<String, Witness>,
    remaining: &mut usize,
    group_probes: &mut usize,
    deadline: Instant,
    quantum: &super::Quantum,
) -> Result<Vec<RouteContent>> {
    let mut routes = Vec::new();
    let mut examined = HashSet::new();
    let mut probes = (*group_probes).min(MAX_GROUP_ROUTE_PROBES / 2);
    let mut scopes = HashMap::new();
    for witness in witnesses.values().filter(|witness| witness.member.pending_after.is_none()) {
        *scopes.entry((witness.content.repertoire.as_str(), witness.content.color.as_str()))
            .or_insert(0_usize) += 1;
    }
    for card in cards {
        if probes == 0 || Instant::now() >= deadline {
            break;
        }
        let Some(witness) = witnesses.get(card) else { continue };
        let content = &witness.content;
        if scopes.get(&(content.repertoire.as_str(), content.color.as_str())).copied().unwrap_or(0) < 2 {
            continue;
        }
        quantum.checkpoint().await;
        // Reserve the materialized address page before SQLite runs. A
        // byte rejection or SQL error may happen before the first row is
        // delivered, so only a completely examined page can refund capacity.
        let page_limit = probes.min(8);
        probes -= page_limit;
        *group_probes -= page_limit;
        let page = daily_reads::study_routes(
            db, card, &content.repertoire, &content.color, None, "",
            page_limit, remaining,
        )?;
        if !page.budget_exhausted {
            let unexamined = page_limit - page.examined;
            probes += unexamined;
            *group_probes += unexamined;
        }
        if page.budget_exhausted {
            break;
        }
        for row in page.routes {
            if Instant::now() >= deadline {
                return Ok(routes);
            }
            if row.line == content.line || !examined.insert(row.line.clone()) {
                continue;
            }
            let Some(raw) = row.route else { continue };
            let Ok(mut route) = serde_json::from_str::<chess::Route>(&raw) else { continue };
            let Ok(board) = chess::position(&route.fen) else { continue };
            let first_learner = usize::from(chess::color_name(board.turn()) != content.color);
            if route.moves.len() % 2 == first_learner {
                route.moves.pop();
            }
            if route.moves.is_empty() || route.moves.len() > chess::MAX_PLIES {
                continue;
            }
            let prepared = study_content::prepare(
                db, &content.repertoire, &content.color, &route, remaining, async || {
                    quantum.checkpoint().await;
                    ensure!(Instant::now() < deadline, Preparing);
                    Ok(())
                },
            ).await;
            if let Ok(prepared) = prepared {
                let version = chess::id(&[&raw]);
                let checkpoint = opening_retry::for_route(db, &row.line, &version)?
                    .map(|miss| (miss.route.ply, miss.assessment));
                routes.push(RouteContent {
                    line: row.line,
                    version,
                    route,
                    start_at: row.start_at,
                    checkpoint,
                    repertoire: content.repertoire.clone(),
                    color: content.color.clone(),
                    prepared,
                });
            }
        }
    }
    Ok(routes)
}

pub(super) async fn connect(
    anchor: &str,
    ready: &HashSet<&str>,
    witnesses: &HashMap<String, Witness>,
    alternates: &[RouteContent],
    limit: usize,
    deadline: Instant,
    quantum: &super::Quantum,
) -> Result<Option<Payload>> {
    debug_assert!(limit > 1);
    let anchor_witness = &witnesses[anchor];
    let scope = &anchor_witness.content;
    let retry = anchor_witness.retry_anchor();
    let mut best: Option<(&RouteContent, Vec<Member>)> = None;
    let mut candidates: Vec<_> = ready.iter().filter_map(|card| witnesses.get(*card))
        .map(|witness| &witness.content)
        .chain(alternates)
        .filter(|other| other.repertoire == scope.repertoire && other.color == scope.color
            && (!retry || (other.line == scope.line && other.version == scope.version)))
        .collect();
    candidates.sort_unstable_by(|a, b| {
        (&a.line, &a.version, a.route.moves.len()).cmp(&(&b.line, &b.version, b.route.moves.len()))
    });
    candidates.dedup_by(|a, b| a.line == b.line && a.version == b.version
        && a.route.moves.len() == b.route.moves.len());

    // The singleton capture already proved authorship for its chosen
    // occurrence. For other prelude moves, use only a bounded captured route
    // that authors the same reply at the same exact root and move prefix.
    let mut authored = HashSet::new();
    if candidates.iter().any(|route| route.start_at > 0) {
        for &card in ready {
            let witness = &witnesses[card];
            let content = &witness.content;
            if content.repertoire == scope.repertoire && content.color == scope.color {
                authored.insert((content.occurrence(witness.member.ply), card));
            }
        }
        for &route in &candidates {
            quantum.checkpoint().await;
            if Instant::now() >= deadline {
                return Ok(None);
            }
            for (ply, card) in route.prepared.authored_occurrences() {
                if ply >= route.start_at && ready.contains(card) {
                    authored.insert((route.occurrence(ply), card));
                }
            }
        }
    }

    for route in candidates {
        quantum.checkpoint().await;
        if Instant::now() >= deadline {
            break;
        }
        let mut seen = HashSet::new();
        let mut members = Vec::new();
        for (ply, card) in route.prepared.authored_occurrences() {
            if let Some((missed, _)) = route.checkpoint {
                if !retry || ply < missed {
                    continue;
                }
            }
            if !ready.contains(card) || seen.contains(card) {
                continue;
            }
            quantum.checkpoint().await;
            if Instant::now() >= deadline {
                return Ok(None);
            }
            if ply < route.start_at && !authored.contains(&(route.occurrence(ply), card)) {
                continue;
            }
            let mut member = witnesses[card].member.clone();
            member.ply = ply;
            seen.insert(card);
            members.push(member);
        }
        let Some(anchor_index) = members.iter().position(|member| member.card == anchor)
        else { continue };
        if members.len() < 2 || (retry && anchor_index != 0) {
            continue;
        }
        // Members already follow authored order. Keep the earliest ones and,
        // if required, use the final slot for the anchor beyond that prefix.
        if anchor_index >= limit {
            members.swap(limit - 1, anchor_index);
        }
        members.truncate(limit);
        let last = members.last().expect("nonempty group").ply;
        if best.as_ref().is_none_or(|(other, assigned)| {
            (std::cmp::Reverse(members.len()), last, &route.line)
                < (std::cmp::Reverse(assigned.len()), assigned.last().expect("nonempty group").ply, &other.line)
        }) {
            best = Some((route, members));
        }
    }
    let Some((content, members)) = best else { return Ok(None) };
    let through = members.last().expect("nonempty group").ply;
    let mut route = content.route.clone();
    route.moves.truncate(through + 1);
    let mut prepared = content.prepared.clone();
    prepared.retain_through(through)?;
    Ok(Some(Payload {
        pass: Pass {
            line: content.line.clone(),
            version: content.version.clone(),
            route,
            balances: vec![None; members.len()],
            members,
            prepared_digest: None,
            focus: anchor_witness.focus.clone(),
            exhausted_focus_repeat: false,
        },
        prepared,
    }))
}

/// Extend an already compiled ordinary presentation using only today's
/// allocated slots on its exact authored suffix. Failure leaves the caller's
/// original payload available.
pub(super) async fn extend_introductions(
    db: &Connection,
    day: &Day,
    payload: &Payload,
    limit: usize,
    remaining: &mut usize,
    group_probes: &mut usize,
    deadline: Instant,
    quantum: &super::Quantum,
) -> Result<Option<Payload>> {
    let mut pass = payload.pass.clone();
    if *group_probes == 0 || pass.members.len() >= limit.min(MAX_GROUP_MEMBERS) || day.opening_paused || day.opening_limit == 0 {
        return Ok(None);
    }
    let overhead = pass.line.len() + std::mem::size_of::<daily_reads::RouteRow>();
    let budget = remaining.checked_sub(overhead).ok_or(Preparing)?;
    *group_probes -= 1;
    let Some(row) = daily_reads::exact_route(db, &payload.prepared.repertoire,
        &payload.prepared.color, &pass.line, budget)? else { return Ok(None) };
    let Some(raw) = row.route else { return Ok(None) };
    let start_at = row.start_at;
    *remaining = budget.checked_sub(raw.len()).ok_or(Preparing)?;
    if chess::id(&[&raw]) != pass.version {
        return Ok(None);
    }
    let mut route: chess::Route = serde_json::from_str(&raw)?;
    let last = pass.members.last().ok_or(Preparing)?.ply;
    if route.moves.len() <= last + 2 {
        return Ok(None);
    }
    let board = chess::position(&route.fen)?;
    let color = &payload.prepared.color;
    let first_learner = usize::from(chess::color_name(board.turn()) != *color);
    if route.moves.len() % 2 == first_learner {
        route.moves.pop();
    }
    let mut prepared = study_content::prepare(
        db, &payload.prepared.repertoire, color, &route, remaining, async || {
            quantum.checkpoint().await;
            ensure!(Instant::now() < deadline, Preparing);
            Ok(())
        },
    ).await?;
    let mut seen: HashSet<String> = pass.members.iter().map(|m| m.card.clone()).collect();
    let mut introduced: HashSet<String> = pass.members.iter().filter(|m| m.introduction)
        .map(|m| m.card.clone()).collect();
    for (ply, card) in prepared.authored_occurrences().filter(|(ply, _)| *ply > last && *ply >= start_at) {
        quantum.checkpoint().await;
        ensure!(Instant::now() < deadline, Preparing);
        if pass.members.len() == limit.min(MAX_GROUP_MEMBERS) {
            break;
        }
        if seen.contains(card) {
            continue;
        }
        let Some(work) = eligible(db, day, card, ply, true, pass.focus.as_deref())? else { continue };
        if !work.member.introduction || work.member.pending_after.is_some() || work.waiting == 0 {
            continue;
        }
        // The stored list describes dependencies outstanding when this slot
        // was allocated. Only still-unintroduced earlier targets count.
        let parents: Option<String> = db.query_row(
            "SELECT CASE WHEN octet_length(parents)<=?4 THEN parents END
             FROM daily_new WHERE day=?1 AND generation=?2 AND card_id=?3 AND committed=0",
            (&day.key, day.opening_head, card, (*remaining).min(4096)), |r| r.get(0),
        ).optional()?.flatten();
        let Some(parents) = parents else { continue };
        *remaining = remaining.checked_sub(parents.len()).ok_or(Preparing)?;
        let parents: Vec<String> = serde_json::from_str(&parents)?;
        if parents.iter().filter(|parent| introduced.contains(*parent)).count() != work.waiting as usize {
            continue;
        }
        seen.insert(card.to_owned());
        introduced.insert(card.to_owned());
        pass.members.push(work.member);
        pass.balances.push(None);
    }
    if pass.members.last().ok_or(Preparing)?.ply == last {
        return Ok(None);
    }
    let through = pass.members.last().ok_or(Preparing)?.ply;
    route.moves.truncate(through + 1);
    prepared.retain_through(through)?;
    pass.route = route;
    Ok(Some(Payload { pass, prepared }))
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
mod tests;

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
