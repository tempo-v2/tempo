//! Queue preparation for taking eligible work along one authored route.
use super::{Day, order::Entry};
use crate::{
    catalog, chess, opening_retry,
    daily_store::Preparing,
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
mod tests {
    use super::*;
    use crate::{daily_store, queue_store, review, study};
    use anyhow::Context;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use serde_json::json;
    use std::{cell::Cell, time::Duration};

    #[test]
    fn retry_on_an_authored_prelude_requires_a_current_exact_prefix() -> Result<()> {
        let files = tempfile::tempdir()?;
        let mut db = crate::db::Database::init(&files.path().join("prelude-retry.sqlite3"))?;
        let now = chrono::Utc::now().timestamp();
        let author = |pgn: &str, start_at, repertoire: Option<&str>| -> Result<String> {
            catalog::save_opening(
                &db,
                &catalog::OpeningInput {
                    name: "Prelude retry proof".into(),
                    color: "white".into(),
                    route: chess::parse_gap_pgn(pgn)?.main,
                    start_at,
                },
                repertoire,
            )
        };
        let root = author("1. Nf3 Nf6 2. g3 g6 3. Bg2 *", 0, None)?;
        let line = author("1. Nf3 Nf6 2. g3 g6 3. Bg2 Bg7 4. O-O *", 6, Some(&root))?;
        author("1. g3 g6 2. Nf3 Nf6 3. Bg2 Bg7 4. O-O *", 4, Some(&root))?;
        let raw: String = db.query_row("SELECT route FROM active_opening_routes WHERE id=?1", [&line], |r| r.get(0))?;
        let route: chess::Route = serde_json::from_str(&raw)?;
        let position = chess::position_id(&chess::board_at(&route,4)?);
        let (card, version, epoch): (String, String, i64) = db.query_row(
            "SELECT a.id,a.answer_version,r.epoch FROM active_opening_position a
             JOIN current_opening_catalog_reply r ON r.card=a.id WHERE a.position_id=?1",
            [&position], |result| Ok((result.get(0)?,result.get(1)?,result.get(2)?)),
        )?;
        db.execute(
            "INSERT INTO learning VALUES(?1,5,3,?2,?2)", (&card, now - 86_400),
        )?;
        db.execute("INSERT INTO attempts(card_id) VALUES(?1)", [&card])?;
        let assessment = db.last_insert_rowid();
        let exact = opening_retry::Address { route_epoch: crate::opening_catalog::line_epoch(&db,&line)?.unwrap(), line, version: chess::id(&[&raw]), ply: 4 };
        opening_retry::record(&db, &exact, &card, &version, epoch, assessment, None, 0)?;
        let required: i64 = db.query_row(
            "SELECT required_completions FROM opening_route_miss WHERE assessment=?1",
            [assessment], |r| r.get(0),
        )?;
        for index in 0..required {
            opening_retry::completed(&db, &format!("other-{index}"))?;
        }
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, now)?;
        let (availability, schedule) = db.query_row(
            "SELECT availability_version,schedule_version FROM prepared_queue WHERE card_id=?1",
            [&card], |r| Ok((r.get(0)?,r.get(1)?)),
        )?;
        let entry = Entry {
            card, kind: "opening".into(), availability, schedule, affects_kind_order: true,
            balance: None, pending_after: None, pending_accepted_at: None, obligation: None,
            opening_retry: Some(assessment), generation: 0, ordinal: 0,
            opening_pass: None, opening_prepared: None, opening_singleton: None,
        };
        let day = daily_store::day(&db, &daily_store::day_at(now)?)?.context("prepared day")?;
        let prepare = |db: &Connection| {
            crate::daily_plan::complete_inline(prepare_one(
                db, &day, None, &entry, &mut daily_store::CAPTURE_BYTES.clone(),
                Instant::now() + Duration::from_secs(2), &daily_store::Quantum::default(),
            ))
        };
        assert!(prepare(&db)?.is_some(), "the original exact prefix is authored");
        let previous = crate::opening_catalog::head(&db, &root, "white")?;
        let staged = crate::opening_catalog::reserve(&db, &root, "white")?;
        let lines = db.prepare("SELECT id FROM active_opening_routes")?.query_map([], |r| r.get::<_,String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for line in lines {
            crate::opening_catalog::stage_line(&db, &root, "white", staged, &line)?;
        }
        let replies = db.prepare("SELECT id FROM active_cards WHERE kind='opening'")?
            .query_map([], |r| r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        for reply in replies {
            crate::opening_catalog::stage_reply(&db, &root, "white", staged, &reply, None)?;
        }
        let revision = db.query_row("SELECT revision FROM opening_line_revision WHERE repertoire=?1",
            [&root], |r| r.get(0))?;
        let replies = crate::opening_catalog::reply_revision(&db, &root)?;
        assert!(crate::opening_catalog::publish(&db, &root, "white", previous, staged, revision, replies)?);
        assert_eq!(crate::opening_catalog::line_epoch(&db,&exact.line)?, Some(exact.route_epoch));
        assert!(opening_retry::offer(&db, assessment, &entry.card)?.is_some(),
            "an uninterrupted Catalog head switch preserves its checkpoint");
        crate::opening_catalog::archive_line(&db, &root)?;
        assert!(opening_retry::offer(&db, assessment, &entry.card)?.is_some(),
            "the transposition preserves the exact reply incarnation");
        assert!(prepare(&db)?.is_none(),
            "a transposition cannot authorize a retired exact prelude");
        db.execute(
            "UPDATE daily_day SET high_water=(SELECT sequence FROM daily_clock WHERE singleton=1)
             WHERE day=?1", [&day.key],
        )?;
        daily_store::prepare_test_day(&mut db, now)?;
        review::next_at(&mut db, study::Next { after: None, dataset: None }, now)?
            .context("ordinary issuance through the independent authored route")?;
        let (actual, route): (String, String) = db.query_row(
            "SELECT q.card_id,json_extract(p.plan,'$.line') FROM queue_issued q
             JOIN queue_opening_pass p ON p.work=q.work",
            [], |row| Ok((row.get(0)?,row.get(1)?)),
        )?;
        assert_eq!(actual, entry.card);
        assert_ne!(route, exact.line);
        assert!(opening_retry::offer(&db, assessment, &entry.card)?.is_some(),
            "ordinary independent issuance does not settle a different route's obligation");
        crate::opening_catalog::archive_line(&db, &exact.line)?;
        assert!(opening_retry::offer(&db, assessment, &entry.card)?.is_none());
        let restored = catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Restored identical route".into(), color: "white".into(),
                route: chess::parse_gap_pgn("1. Nf3 Nf6 2. g3 g6 3. Bg2 Bg7 4. O-O *")?.main,
                start_at: 6,
            },
            Some(&root),
        )?;
        assert_eq!(restored, exact.line, "the actual Catalog restored the same payload");
        assert_ne!(crate::opening_catalog::line_epoch(&db,&restored)?, Some(exact.route_epoch));
        assert_eq!(crate::opening_catalog::reply_epoch(&db,&entry.card)?,Some(epoch));
        assert!(opening_retry::offer(&db, assessment, &entry.card)?.is_none(),
            "a restored line and continuously live transposed reply must not revive its old miss");
        Ok(())
    }

    #[test]
    fn alternate_routes_stop_after_first_unadmitted_probe() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let db = crate::db::Database::init(&directory.path().join("alternate-budget.sqlite3"))?;
        let route = chess::parse_gap_pgn("1. e4 e5 2. Nf3 *")?.main;
        let repertoire = catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Two witnessed moves".into(),
                color: "white".into(),
                route: route.clone(),
                start_at: 0,
            },
            None,
        )?;
        for opponent in ["b8c6", "g8f6", "d7d6", "f8c5", "c7c6", "a7a6", "b7b6", "f7f6"] {
            let mut alternative = route.clone();
            alternative.moves.push(opponent.to_owned());
            catalog::save_opening(&db, &catalog::OpeningInput {
                name: "Alternate".into(), color: "white".into(),
                route: alternative, start_at: 0,
            }, Some(&repertoire))?;
        }
        let (line, raw): (String, String) = db.query_row(
            "SELECT id,route FROM active_opening_routes WHERE id=?1",
            [&repertoire],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let prepared = study_content::prepare_test(&db, &repertoire, "white", &route)?;
        let content = RouteContent {
            line,
            version: chess::id(&[&raw]),
            route,
            start_at: 0,
            checkpoint: None,
            repertoire,
            color: "white".into(),
            prepared,
        };
        let witnesses: HashMap<_, _> = content
            .prepared
            .authored_occurrences()
            .map(|(ply, card)| {
                (
                    card.to_owned(),
                    Witness {
                        member: Member {
                            ply,
                            card: card.to_owned(),
                            schedule: 0,
                            availability: 0,
                            pending_after: None,
                            pending_accepted_at: None,
                            obligation: None,
                            opening_retry: None,
                            introduction: false,
                            review_slot: true,
                            game: None,
                        },
                        content: content.clone(),
                        focus: None,
                    },
                )
            })
            .collect();
        assert_eq!(witnesses.len(), 2);
        let addressed = Cell::new(0);
        let cards = witnesses
            .keys()
            .map(String::as_str)
            .inspect(|_| addressed.set(addressed.get() + 1));
        let mut remaining = 0;
        let mut group_probes = MAX_GROUP_ROUTE_PROBES;
        let quantum = super::super::Quantum::default();
        let alternates = crate::daily_plan::complete_inline(alternate_routes(
            &db,
            cards,
            &witnesses,
            &mut remaining,
            &mut group_probes,
            Instant::now() + Duration::from_secs(3),
            &quantum,
        ))?;
        assert!(alternates.is_empty());
        assert_eq!(group_probes, MAX_GROUP_ROUTE_PROBES - 8);
        assert_eq!(
            addressed.get(),
            1,
            "the first budget failure must stop further probes"
        );
        Ok(())
    }

    #[test]
    fn ready_group_keeps_late_anchor_on_shortest_prefix() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = crate::db::Database::init(&directory.path().join("shortest-prefix.sqlite3"))?;
        crate::catalog::save_opening(
            &db,
            &crate::catalog::OpeningInput {
                name: "Italian".into(),
                color: "white".into(),
                route: chess::parse_gap_pgn(
                    "1. e4 e5 2. Nf3 Nc6 3. Bc4 Bc5 4. c3 Nf6 5. d4 exd4 6. b4 *",
                )?.main,
                start_at: 0,
            },
            None,
        )?;
        let now = chrono::Utc::now().timestamp();
        db.execute("UPDATE new_opening_settings SET opening_limit=0", [])?;
        db.execute(
            "INSERT INTO learning
             SELECT id,5,3,?1,CASE WHEN answers IN (json_array('c2c3'),json_array('b2b4')) THEN ?2 ELSE ?1 END
             FROM active_cards WHERE kind='opening'",
            (now - 172_800, now + 172_800),
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, now)?;
        let day = daily_store::day_at(now)?;
        db.execute("UPDATE daily_due SET ordinal=ordinal+100 WHERE kind='opening'", [])?;
        assert_eq!(db.execute(
            "UPDATE daily_due SET ordinal=0
             WHERE day=?1 AND generation=(SELECT due_head FROM daily_day WHERE day=?1)
               AND card_id=(SELECT id FROM active_cards WHERE answers=json_array('d2d4'))",
            [&day],
        )?, 1);
        db.execute("UPDATE study_order_state SET basis=NULL", [])?;
        daily_store::order::prepare_test(&mut db, now)?;

        let entry = daily_store::order::head(&db, &day)?.context("ready anchor pass")?;
        let pass: Pass = serde_json::from_str(entry.opening_pass.as_deref().context("opening pass")?)?;
        let plies: Vec<_> = pass.members.iter().map(|member| member.ply).collect();
        assert_eq!(plies, [0, 2, 4, 8]);
        assert_eq!(pass.route.moves.len(), 9);
        let issued = review::next_at(&mut db, study::Next { after: None, dataset: None }, now)?
            .context("issued shortest pass")?;
        assert_eq!(serde_json::to_value(issued)?["opening"]["prompts"], 5);
        Ok(())
    }

    #[test]
    fn ordinary_spanish_chain_survives_restart_and_charges_each_issued_target() -> Result<()> {
        ordinary_spanish_pass(0)
    }

    #[test]
    fn ordinary_spanish_mixes_reviews_and_allocated_introductions() -> Result<()> {
        ordinary_spanish_pass(2)
    }

    fn ordinary_spanish_pass(reviews: i64) -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("ordinary-spanish.sqlite3");
        let mut db = crate::db::Database::init(&path)?;
        let now = chrono::Utc::now().timestamp();
        let day = daily_store::day_at(now)?;
        db.execute("UPDATE new_opening_settings SET opening_limit=?1,tactic_limit=0", [8 - reviews])?;
        catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Open Spanish".into(), color: "white".into(),
            route: chess::parse_gap_pgn(
                "1. e4 e5 2. Nf3 Nc6 3. Bb5 a6 4. Ba4 Nf6 5. O-O Nxe4 6. d4 b5 7. Bb3 d5 8. dxe5 Be6 9. c3 *",
            )?.main,
            start_at: 0,
        }, None)?;
        if reviews != 0 {
            db.execute(
                "INSERT INTO learning SELECT id,5,3,?1,?1 FROM active_cards
                 WHERE answers IN (json_array('e2e4'),json_array('g1f3'))",
                [now - 172_800],
            )?;
        }
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, now)?;
        let entry = daily_store::order::head(&db, &day)?.context("prepared ordinary pass")?;
        let pass: Pass = serde_json::from_str(entry.opening_pass.as_deref().context("prepared members")?)?;
        assert_eq!(pass.members.iter().map(|member| member.ply).collect::<Vec<_>>(),
            [0, 2, 4, 6, 8, 10, 12, 14]);
        let charged = |db: &Connection| -> Result<i64> {
            Ok(db.query_row("SELECT opening_charged FROM daily_day WHERE day=?1",
                [&day], |row| row.get(0))?)
        };
        assert_eq!(charged(&db)?, 0);
        let mut view = serde_json::to_value(review::next_at(&mut db,
            study::Next { after: None, dataset: None }, now)?.context("issued ordinary Spanish")?)?;
        let run = view["opening"]["run"].clone();
        let dataset = view["dataset"].clone();
        let command = |db: &mut Connection, view: &serde_json::Value, action| -> Result<serde_json::Value> {
            Ok(review::opening_command_at(db, serde_json::from_value(json!({
                "dataset": dataset, "run": view["opening"]["run"],
                "revision": view["opening"]["revision"], "action": action,
            }))?, now)?["view"].clone())
        };
        for (index, movement) in ["e2e4","g1f3","f1b5","b5a4","e1g1","d2d4","a4b3","d4e5"].into_iter().enumerate() {
            assert_eq!(view["opening"]["run"], run);
            assert_eq!(charged(&db)?, (index as i64 + 1 - reviews).max(0));
            view = command(&mut db, &view, json!({"kind":"play","movement":movement}))?;
            assert_eq!(view["opening"]["feedback"]["rating"], "Good");
            assert_eq!(charged(&db)?, (index as i64 + 1 - reviews).max(0));
            if index == 2 {
                drop(db);
                db = crate::db::Database::open(&path)?;
                queue_store::invalidate_saved_order(&db)?;
            }
            if index != 7 {
                db.flush_prepared_statement_cache();
                db.authorizer(Some(|event: AuthContext| match event.action {
                    AuthAction::Read { table_name: "opening_catalog_line", column_name: "drill_path" | "drill_root" }
                    | AuthAction::Read { table_name: "daily_new", column_name: "parents" } => Authorization::Deny,
                    _ => Authorization::Allow,
                }));
                view = command(&mut db, &view, json!({"kind":"advance"}))?;
                db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
            }
        }
        assert_eq!(charged(&db)?, 8 - reviews);
        assert_eq!(db.query_row("SELECT count(*) FROM attempts WHERE result IS NOT NULL", [],
            |row| row.get::<_,i64>(0))?, 8);
        Ok(())
    }

    #[test]
    fn retained_review_advances_with_paused_stale_intake_and_no_unrelated_catalog_read() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = crate::db::Database::init(&directory.path().join("review-pass.sqlite3"))?;
        let now = chrono::Utc::now().timestamp();
        catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Review pair".into(), color: "white".into(),
            route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 *")?.main, start_at: 0,
        }, None)?;
        db.execute("INSERT INTO learning SELECT id,5,3,?1,?1 FROM active_cards", [now - 172_800])?;
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, now)?;
        let view = serde_json::to_value(review::next_at(&mut db,
            study::Next { after: None, dataset: None }, now)?.context("issued review pair")?)?;
        let command = |view: &serde_json::Value, action| serde_json::from_value(json!({
            "dataset": view["dataset"], "run": view["opening"]["run"],
            "revision": view["opening"]["revision"], "action": action,
        }));
        let accepted = review::opening_command_at(&mut db, command(&view, json!({"kind":"play","movement":"e2e4"}))?, now)?;
        assert_eq!(accepted["view"]["opening"]["feedback"]["rating"], "Good");
        db.execute("UPDATE new_opening_settings SET paused=1", [])?;
        db.execute("UPDATE daily_day SET openings_version=NULL", [])?;
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|event: AuthContext| match event.action {
            AuthAction::Read { table_name: "active_cards", .. } if event.accessor.is_none() => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let next = review::opening_command_at(&mut db,
            command(&accepted["view"], json!({"kind":"advance"}))?, now)?;
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        assert_eq!(next["view"]["opening"]["run"], view["opening"]["run"]);
        assert_eq!(next["view"]["opening"]["role"], "scheduled");
        assert_eq!(next["view"]["opening"]["phase"], "prompt");
        Ok(())
    }

    #[test]
    fn dependent_introduction_mix_uses_only_current_ready_lanes() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = crate::db::Database::init(&directory.path().join("mix-pass.sqlite3"))?;
        let now = chrono::Utc::now().timestamp();
        let day = daily_store::day_at(now)?;
        catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Introduction chain".into(), color: "white".into(),
            route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Bb5 *")?.main, start_at: 0,
        }, None)?;
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES('due-tactic','tactic','Due','white',?1,'due-tactic',json_array('e2e4'))",
            [chess::fen(&chess::position("")?)],
        )?;
        db.execute("INSERT INTO learning VALUES('due-tactic',5,3,?1,?1)", [now - 172_800])?;
        db.execute("UPDATE new_opening_settings SET opening_limit=3,tactic_limit=0", [])?;
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, now)?;
        db.execute("UPDATE daily_day SET mix_balance=1000000 WHERE day=?1", [&day])?;
        db.execute("UPDATE study_order_state SET basis=NULL", [])?;
        daily_store::order::prepare_test(&mut db, now)?;
        let mut view = serde_json::to_value(review::next_at(&mut db,
            study::Next { after: None, dataset: None }, now)?.context("issued chain")?)?;
        let run = view["opening"]["run"].clone();
        let balance = |db: &Connection| -> Result<i64> {
            Ok(db.query_row("SELECT mix_balance FROM daily_day WHERE day=?1", [&day], |r| r.get(0))?)
        };
        let command = |db: &mut Connection, view: &serde_json::Value, action| -> Result<serde_json::Value> {
            Ok(review::opening_command_at(db, serde_json::from_value(json!({
                "dataset": view["dataset"], "run": view["opening"]["run"],
                "revision": view["opening"]["revision"], "action": action,
            }))?, now)?["view"].clone())
        };
        for movement in ["e2e4", "g1f3"] {
            let before = balance(&db)?;
            view = command(&mut db, &view, json!({"kind":"play","movement":movement}))?;
            assert_eq!(view["opening"]["feedback"]["rating"], "Good");
            view = command(&mut db, &view, json!({"kind":"advance"}))?;
            assert_eq!(view["opening"]["run"], run);
            assert_eq!(balance(&db)?, crate::daily_plan::opening_pass_balance(before, 1, 1, true));
        }
        Ok(())
    }

    #[test]
    fn published_independent_route_retry_preempts_prepared_introduction() -> Result<()> {
        independent_route_retry(false, false, false)
    }

    #[test]
    fn held_possible_retry_does_not_accept_changed_for_valid_retained_advance() -> Result<()> {
        independent_route_retry(true, false, false)
    }

    #[test]
    fn unwitnessed_pending_opening_does_not_accept_changed_for_retained_advance() -> Result<()> {
        independent_route_retry(false, true, false)
    }

    #[test]
    fn obsolete_spacing_checkpoint_does_not_delay_retained_advance() -> Result<()> {
        independent_route_retry(false, false, true)
    }

    fn independent_route_retry(held: bool, unwitnessed: bool, obsolete: bool) -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = crate::db::Database::init(&directory.path().join("priority-pass.sqlite3"))?;
        let now = chrono::Utc::now().timestamp();
        let day = daily_store::day_at(now)?;
        catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Ordinary".into(), color: "white".into(),
            route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 *")?.main, start_at: 0,
        }, None)?;
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, now)?;
        let active = review::next_at(&mut db, study::Next { after: None, dataset: None }, now)?
            .context("issued ordinary pass")?;
        let view = serde_json::to_value(active)?;
        let command = |view: &serde_json::Value, action| serde_json::from_value(json!({
            "dataset": view["dataset"], "run": view["opening"]["run"],
            "revision": view["opening"]["revision"], "action": action,
        }));
        let line = catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Independent retry".into(), color: "white".into(),
            route: chess::parse_gap_pgn("1. d4 *")?.main, start_at: 0,
        }, None)?;
        let (card, version, epoch, raw): (String, String, i64, String) = db.query_row(
            "SELECT c.id,c.answer_version,r.epoch,a.route FROM cards c
             JOIN current_opening_catalog_reply r ON r.card=c.id
             JOIN active_opening_routes a ON a.id=?1 WHERE c.repertoire_id=?1",
            [&line], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)),
        )?;
        db.execute("INSERT INTO learning VALUES(?1,5,3,?2,?2)", (&card, now - 86_400))?;
        db.execute("INSERT INTO attempts(card_id) VALUES(?1)", [&card])?;
        let assessment = db.last_insert_rowid();
        let address = opening_retry::Address {
            route_epoch: crate::opening_catalog::line_epoch(&db, &line)?.context("current route")?,
            line, version: chess::id(&[&raw]), ply: 0,
        };
        opening_retry::record(&db, &address, &card, &version, epoch, assessment, None, 0)?;
        db.execute("UPDATE opening_route_miss SET required_completions=3 WHERE assessment=?1", [assessment])?;
        if !unwitnessed {
            for other in ["other-a", "other-b"] {
                opening_retry::completed(&db, other)?;
            }
        }
        let accepted = review::opening_command_at(&mut db, command(&view, json!({"kind":"play","movement":"e2e4"}))?, now)?;
        assert_eq!(accepted["view"]["opening"]["feedback"]["rating"], "Good");
        while !queue_store::seed_batch(&mut db)? {}
        if obsolete {
            db.execute("UPDATE opening_route_miss SET route_epoch=route_epoch+1 WHERE assessment=?1", [assessment])?;
            daily_store::prepare_test_day(&mut db, now)?;
            assert!(db.query_row("SELECT EXISTS(SELECT 1 FROM opening_route_miss WHERE assessment=?1)",
                [assessment], |row| row.get::<_,bool>(0))?);
            assert!(!opening_retry::possibly_ready(&db)?);
            db.execute("UPDATE study_order_state SET basis=NULL", [])?;
            let resumed = review::opening_command_at(&mut db,
                command(&accepted["view"], json!({"kind":"advance"}))?, now)?;
            assert_eq!(resumed["view"]["opening"]["run"], view["opening"]["run"]);
            assert_eq!(resumed["view"]["opening"]["role"], "teach");
            return Ok(());
        }
        if held || unwitnessed {
            if held {
                queue_store::hold_card(&db, &card, "opening", None)?;
            } else {
                db.execute(
                    "INSERT INTO queue_pending(card_id,kind,availability,available_after,accepted_at)
                     SELECT card_id,kind,availability_version,0,?2 FROM prepared_queue WHERE card_id=?1",
                    (&card,now),
                )?;
            }
            let advance = command(&accepted["view"], json!({"kind":"advance"}))?;
            assert!(matches!(review::opening_command_at(&mut db, advance, now),
                Err(error) if error.is::<Preparing>()));
            assert_eq!(db.query_row("SELECT opening_charged FROM daily_day WHERE day=?1", [&day], |r| r.get::<_,i64>(0))?, 1);
            daily_store::prepare_test_day(&mut db, now)?;
            let resumed = review::opening_command_at(&mut db,
                command(&accepted["view"], json!({"kind":"advance"}))?, now)?;
            assert_eq!(resumed["view"]["opening"]["run"], view["opening"]["run"]);
            assert_eq!(resumed["view"]["opening"]["role"], "teach");
            return Ok(());
        }
        daily_store::prepare_test_day(&mut db, now)?;
        let head = daily_store::order::head(&db, &day)?.context("published retry")?;
        let plan: Pass = serde_json::from_str(head.opening_pass.as_deref().context("retry witness")?)?;
        assert_eq!(plan.members[0].opening_retry, Some(assessment));
        let changed = review::opening_command_at(&mut db, command(&accepted["view"], json!({"kind":"advance"}))?, now)?;
        assert_eq!(changed["view"]["opening"]["phase"], "changed");
        assert_eq!(db.query_row("SELECT opening_charged FROM daily_day WHERE day=?1", [&day], |r| r.get::<_,i64>(0))?, 1);
        Ok(())
    }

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
        // Seed the same staged allocation representation used by the
        // worker's large-lane publication before issuing any target.
        let generation = daily_store::stage_allocation(day.clone(), "opening")(&mut db)?;
        db.execute(
            "INSERT INTO daily_new SELECT day,card_id,kind,ordinal,availability_version,parents,waiting,committed,?2
             FROM daily_new WHERE day=?1 AND kind='opening' AND generation=0 AND committed=0",
            (&day,generation),
        )?;
        db.execute(
            "INSERT INTO daily_new_parent SELECT n.generation,p.value,n.card_id
             FROM daily_new n CROSS JOIN json_each(n.parents) p
             WHERE n.day=?1 AND n.kind='opening' AND n.generation=?2",
            (&day,generation),
        )?;
        db.execute("DELETE FROM daily_new WHERE day=?1 AND kind='opening' AND generation=0 AND committed=0", [&day])?;
        db.execute("UPDATE daily_new_stage SET expires=NULL WHERE generation=?1", [generation])?;
        db.execute("UPDATE daily_day SET opening_new_head=?2 WHERE day=?1", (&day,generation))?;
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
        assert_eq!(pass.members.len(), 1, "unavailable optional prerequisite evidence leaves the parent");
        assert_ne!(pass.members[0].card, child);
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        db.execute("UPDATE study_order_state SET basis=NULL", [])?;
        daily_store::order::prepare_test(&mut db, now)?;
        let entry = daily_store::order::head(&db, &day)?.context("prepared parent and child")?;
        let pass: Pass = serde_json::from_str(entry.opening_pass.as_deref().context("group witness")?)?;
        assert_eq!(pass.members.len(), 2);
        assert_eq!(pass.members[1].card, child);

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
        // Represent the accepted parent's deferred tail using the actual
        // staged-generation dependency and accepted-parent worker marker.
        let generation = daily_store::day(&db, &day)?.context("day")?.opening_head;
        assert!(generation > 0);
        db.execute("UPDATE daily_new SET waiting=1 WHERE day=?1 AND generation=?2 AND card_id=?3", (&day,generation,&child))?;
        db.execute("INSERT INTO daily_new_parent VALUES(?1,?2,?3)", (generation,&pass.members[0].card,&child))?;
        db.execute("INSERT INTO daily_new_unlock VALUES(?1,?2)", (generation,&pass.members[0].card))?;

        // A pending confirmation which is still waiting cannot preempt the
        // already prepared introduction, even when it invalidates the order.
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured)
             VALUES('waiting-capture','tactic','Waiting','white',?1,?2,json_array('e2e4'),1)",
            (chess::fen(&chess::position("")?), chess::position_id(&chess::position("")?)),
        )?;
        crate::capture_recall::restart(&db, "waiting-capture", opening_retry::completion_basis(&db)?)?;
        queue_store::enqueue_capture_recall(&db, "waiting-capture", now)?;
        assert!(crate::capture_recall::waiting(&db, "waiting-capture")?);
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|context: AuthContext| match context.action {
            AuthAction::Read { table_name: "opening_catalog_line", column_name: "drill_path" | "drill_root" }
            | AuthAction::Read { table_name: "daily_new", column_name: "parents" } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let next = review::opening_command_at(&mut db, command(&accepted["view"], json!({"kind":"advance"}))?, now)?;
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        assert_eq!(next["view"]["opening"]["run"], view["opening"]["run"]);
        assert_eq!(next["view"]["opening"]["role"], "teach");
        assert_eq!(db.query_row("SELECT card_id FROM queue_issued WHERE kind='opening'", [], |row| row.get::<_, String>(0))?, child);
        assert!(!db.query_row("SELECT EXISTS(SELECT 1 FROM daily_new_parent WHERE (generation,parent,child)=(?1,?2,?3))",
            (generation,&pass.members[0].card,&child), |row| row.get::<_,bool>(0))?);
        assert_eq!(db.query_row("SELECT opening_charged FROM daily_day WHERE day=?1", [&day], |row| row.get::<_,i64>(0))?, 2);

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
