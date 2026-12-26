//! Combined opening coverage for each side. Inputs are immutable, published
//! authored replies and explicit coverage marks. Each game or model path
//! stops at its first outcome.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, ensure};
use pgn_reader::shakmaty::{Chess, Color, Position};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::{PRIORITY_HORIZON, STARTING_FEN, exclusion};
use crate::{catalog, chess, games, opening_variants, optional_read};

pub(super) const MAX_OUTPUT_BYTES: usize = 32 * 1024 * 1024;
const MAX_TARGETS: usize = 128;
const MAX_FACTS: usize = 100_000;
const MAX_GAMES: u64 = 32_768;
const MAX_ROWS: usize = 32_768;
const MAX_ROW_PROOF_POSITIONS: usize = 128;
const MAX_PROOF_POSITIONS: usize = 131_072;

type Contributors = BTreeSet<usize>;

#[derive(Default, Serialize)]
struct Marks {
    all: bool,
    targets: Contributors,
}

impl Marks {
    fn cuts(&self, active: &Contributors) -> bool {
        self.all || !active.is_empty() && active.is_subset(&self.targets)
    }
}

#[derive(Serialize, Default)]
struct Rule {
    authored: BTreeMap<String, Contributors>,
    held: Contributors,
    excluded: BTreeMap<String, Marks>,
}

impl Rule {
    fn live_reply(&self, reply: &str, active: &Contributors) -> bool {
        let marked = self.excluded.get(reply);
        self.authored.get(reply).is_some_and(|owners| {
            owners
                .intersection(active)
                .any(|id| marked.is_none_or(|marked| !marked.all && !marked.targets.contains(id)))
        })
    }
}

#[derive(Serialize)]
pub(super) struct Side {
    pub color: String,
    #[serde(skip)]
    targets: Vec<Target>,
    through: u32,
    #[serde(skip)]
    variant_witnesses: BTreeMap<String, Contributors>,
    target_count: usize,
    rules: BTreeMap<String, Rule>,
}

#[derive(Serialize)]
struct Target {
    id: String,
    name: String,
    variant: bool,
    base: String,
    #[serde(skip)]
    basis: Option<opening_variants::Basis>,
}

fn record(
    facts: &mut BTreeMap<String, Rule>,
    fen: &str,
    target: usize,
    replies: impl IntoIterator<Item = String>,
    held: bool,
    budget: &mut usize,
    stopped: &dyn Fn() -> bool,
) -> Result<()> {
    ensure!(*budget > 0 && !stopped(), optional_read::Unavailable);
    *budget -= 1;
    let board = chess::position(fen)?;
    let fen = chess::fen(&board);
    let position = facts
        .entry(chess::position_key(&fen).to_owned())
        .or_default();
    if held {
        position.held.insert(target);
    } else {
        for reply in replies {
            position.authored.entry(reply).or_default().insert(target);
        }
    }
    Ok(())
}

pub(super) fn capture(db: &Connection, stopped: &dyn Fn() -> bool) -> Result<Vec<Side>> {
    let mut budget = MAX_FACTS;
    let marks = exclusion::capture(db, stopped)?;
    let mut sides = Vec::new();
    for learner in [Color::White, Color::Black] {
        let color = chess::color_name(learner);
        let mut targets = Vec::new();
        let mut labels = Vec::new();
        let mut facts = BTreeMap::<String, Rule>::new();
        let mut variant_witnesses = BTreeMap::<String, Contributors>::new();
        let mut after = String::new();
        while let Some(base) = catalog::next_repertoire(db, color, &after)? {
            let check = || {
                ensure!(!stopped(), optional_read::Unavailable);
                Ok(())
            };
            check()?;
            ensure!(targets.len() < MAX_TARGETS, optional_read::Unavailable);
            let target = targets.len();
            targets.push(base.clone());
            let name = catalog::repertoire_label(db, &base, color)?.unwrap_or_else(|| base.clone());
            labels.push(Target {
                id: base.clone(),
                name: name.clone(),
                variant: false,
                base: base.clone(),
                basis: None,
            });
            for reply in catalog::coverage_forecast_replies(db, &base, color, &check)? {
                record(
                    &mut facts,
                    &reply.fen,
                    target,
                    reply.answers,
                    reply.quarantined,
                    &mut budget,
                    stopped,
                )?;
            }
            for variant in opening_variants::list(db, &base, color)? {
                ensure!(
                    targets.len() < MAX_TARGETS && !stopped(),
                    optional_read::Unavailable
                );
                let book = opening_variants::resolve(db, &base, color, &variant.id, stopped)?;
                for fen in book.shared_fens().chain(book.local_fens()) {
                    ensure!(budget > 0 && !stopped(), optional_read::Unavailable);
                    budget -= 1;
                    variant_witnesses
                        .entry(chess::position_key(fen).into())
                        .or_default()
                        .insert(targets.len());
                }
                for reply in book.replies.values() {
                    record(
                        &mut facts,
                        &reply.fen,
                        targets.len(),
                        [reply.movement.clone()],
                        false,
                        &mut budget,
                        stopped,
                    )?;
                }
                for position in &book.quarantined {
                    if let Some(fen) = book.shared_fen(position) {
                        record(
                            &mut facts,
                            fen,
                            targets.len(),
                            [],
                            true,
                            &mut budget,
                            stopped,
                        )?;
                    }
                }
                labels.push(Target {
                    id: variant.id.clone(),
                    name: format!("{} · {}", name, variant.name),
                    variant: true,
                    base: base.clone(),
                    basis: Some(opening_variants::basis(db, &base, color, &variant.id)?),
                });
                targets.push(variant.id);
            }
            after = base;
        }
        for mark in marks.iter().filter(|mark| mark.color == color) {
            ensure!(!stopped(), optional_read::Unavailable);
            let target = targets.iter().position(|target| target == &mark.target);
            if mark.target.is_empty() || target.is_some() {
                let board = chess::board_at(&mark.route, mark.route.moves.len())?;
                let fen = chess::fen(&board);
                let edge = facts
                    .entry(chess::position_key(&fen).into())
                    .or_default()
                    .excluded
                    .entry(mark.movement.clone())
                    .or_default();
                if let Some(target) = target {
                    edge.targets.insert(target);
                } else {
                    edge.all = true;
                }
            }
        }
        sides.push(Side {
            color: color.into(),
            targets: labels,
            through: PRIORITY_HORIZON,
            variant_witnesses,
            target_count: targets.len(),
            rules: facts,
        });
    }
    Ok(sides)
}

#[derive(Serialize, Deserialize)]
pub(super) struct VariantWitness {
    position: String,
    movement: String,
    variant: String,
    base: String,
    basis: opening_variants::Basis,
}

struct DecisionProbe {
    ply: usize,
    has_reply: bool,
    position: String,
    played: Option<String>,
    marked: BTreeSet<String>,
    covered: bool,
}

impl DecisionProbe {
    fn observe(
        &mut self,
        db: &Connection,
        color: &str,
        target: &str,
        reply: Option<&str>,
        held: bool,
    ) -> Result<()> {
        if self.marked.contains(target) {
            return Ok(());
        }
        if let Some(played) = &self.played {
            self.has_reply = true;
            self.covered |= reply == Some(played);
        } else {
            ensure!(!held, catalog::Stale);
            if let Some(reply) = reply {
                ensure!(
                    exclusion::covers_edge(db, color, &self.position, target, reply)?,
                    catalog::Stale
                );
            }
        }
        Ok(())
    }
}

/// A ranking generation can outlive an independent edit. Revalidate the
/// addressed route against current content when its authoring basis changes.
/// Ranking evidence is unnecessary for this operation.
pub(super) fn revalidate(
    db: &Connection,
    color: &str,
    route: &chess::Route,
    position: &str,
    witnesses: &[VariantWitness],
    stopped: &dyn Fn() -> bool,
) -> Result<()> {
    let mut marked = BTreeSet::new();
    let mut probes = Vec::new();
    chess::visit_route(route, |ply, board, movement| {
        ensure!(!stopped(), optional_read::Unavailable);
        let position = chess::position_id(board);
        let played = chess::uci(movement);
        marked.extend(exclusion::edge_targets(db, color, &position, &played)?);
        ensure!(!marked.contains(""), catalog::Stale);
        if chess::color_name(board.turn()) == color {
            probes.push(DecisionProbe {
                ply,
                has_reply: false,
                position,
                played: Some(played),
                marked: marked.clone(),
                covered: false,
            });
        }
        Ok(())
    })?;
    // The final opponent edge can decline the last contributor. Earlier
    // decisions keep their own marks so a transposition can still take over.
    if let Some(previous) = probes.last_mut() {
        previous.marked.clone_from(&marked);
    }
    probes.push(DecisionProbe {
        ply: route.moves.len(),
        has_reply: false,
        position: position.into(),
        played: None,
        marked,
        covered: false,
    });

    let mut after = String::new();
    let mut scopes = 0;
    let mut roster = Vec::new();
    let mut bases = Vec::new();
    while let Some(base) = catalog::next_repertoire(db, color, &after)? {
        let variants = opening_variants::list(db, &base, color)?;
        scopes += 1 + variants.len();
        ensure!(
            scopes <= MAX_TARGETS && !stopped(),
            optional_read::Unavailable
        );
        let mut inherited_terminal = None;
        for probe in probes.iter_mut().filter(|probe| !probe.covered) {
            ensure!(!stopped(), optional_read::Unavailable);
            let Some(reply) = catalog::current_opening_reply(db, &base, &probe.position)? else {
                continue;
            };
            let reply_move = if reply.quarantined {
                None
            } else {
                let [movement]: [String; 1] = serde_json::from_str(&reply.answers)?;
                Some(movement)
            };
            if probe.played.is_none() {
                inherited_terminal = Some(reply_move.clone());
            } else if probe.marked.contains(&base)
                && variants.iter().any(|v| !probe.marked.contains(&v.id))
            {
                // Marking the base does not remove a surviving variant's
                // possible inheritance. Only a current witness can prove it.
                probe.has_reply = true;
            }
            probe.observe(db, color, &base, reply_move.as_deref(), reply.quarantined)?;
        }
        bases.push(base.clone());
        after.clone_from(&base);
        if !variants.is_empty() {
            roster.push((base, variants, inherited_terminal));
        }
    }

    let terminal = probes.last().expect("the addressed decision is included");
    for (_, variants, inherited) in &roster {
        for variant in variants {
            ensure!(!stopped(), optional_read::Unavailable);
            if !terminal.marked.contains(&variant.id) {
                let possible_shared = match inherited {
                    Some(Some(reply)) => {
                        !exclusion::covers_edge(db, color, position, &variant.id, reply)?
                    }
                    Some(None) => true,
                    None => false,
                };
                // At the exact gap, raw local ancestry or possible inheritance
                // needs a currently resolved witness before declaring it open.
                ensure!(
                    !possible_shared
                        && !opening_variants::has_local_coverage_address(
                            db,
                            &variant.id,
                            position
                        )?,
                    catalog::Stale
                );
            }
        }
    }

    let mut current_bases = BTreeMap::new();
    for probe in probes
        .iter_mut()
        .filter(|probe| probe.played.is_some() && !probe.covered)
    {
        for witness in witnesses.iter().filter(|witness| {
            witness.position == probe.position
                && probe.played.as_ref() == Some(&witness.movement)
                && !probe.marked.contains(&witness.variant)
        }) {
            ensure!(!stopped(), optional_read::Unavailable);
            let still_live = roster.iter().any(|(base, variants, _)| {
                base == &witness.base
                    && variants.iter().any(|variant| variant.id == witness.variant)
            });
            if !still_live {
                continue;
            }
            let current = match current_bases.entry((&witness.base, &witness.variant)) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => entry.insert(
                    opening_variants::basis(db, &witness.base, color, &witness.variant)?,
                ),
            };
            if *current == witness.basis {
                probe.covered = true;
                break;
            }
        }
    }
    // A move before an authored start may be legal setup history even
    // without an answer card. Recheck its exact path and remaining owners.
    for probe in probes
        .iter_mut()
        .filter(|p| p.played.is_some() && !p.covered && !p.has_reply)
    {
        // Setup history cannot overrule a newly published local decision.
        // An unresolved variant address requires a fresh ranked witness.
        for (_, variants, _) in &roster {
            for variant in variants {
                ensure!(!stopped(), optional_read::Unavailable);
                ensure!(
                    probe.marked.contains(&variant.id)
                        || !opening_variants::has_local_coverage_address(
                            db,
                            &variant.id,
                            &probe.position,
                        )?,
                    catalog::Stale
                );
            }
        }
        for base in &bases {
            ensure!(!stopped(), optional_read::Unavailable);
            if !probe.marked.contains(base)
                && catalog::published_setup_prefix(
                    db,
                    base,
                    color,
                    &route.fen,
                    &route.moves[..=probe.ply],
                )?
            {
                probe.covered = true;
                break;
            }
        }
    }
    ensure!(
        probes
            .iter()
            .all(|probe| probe.played.is_none() || probe.covered),
        catalog::Stale
    );
    Ok(())
}

impl Side {
    fn destinations(
        &self,
        route: &chess::Route,
    ) -> Result<(Vec<usize>, Option<String>, Vec<VariantWitness>)> {
        let mut active: Contributors = (0..self.target_count).collect();
        let mut reached = Contributors::new();
        let mut mismatched = Contributors::new();
        let mut last = Contributors::new();
        let mut witnesses = Vec::new();
        chess::visit_route(route, |_, board, movement| {
            let fen = chess::fen(board);
            let key = chess::position_key(&fen);
            let rule = self.rules.get(key);
            reached.extend(
                self.variant_witnesses
                    .get(key)
                    .into_iter()
                    .flatten()
                    .copied(),
            );
            let movement = chess::uci(movement);
            let marked = rule.and_then(|rule| rule.excluded.get(&movement));
            if let Some(marked) = marked {
                active.retain(|owner| !marked.all && !marked.targets.contains(owner));
            }
            if chess::color_name(board.turn()) == self.color {
                last = rule
                    .and_then(|rule| rule.authored.get(&movement))
                    .map(|owners| owners.intersection(&active).copied().collect())
                    .unwrap_or_default();
                // Any one contributor may later be excluded independently.
                for (target, basis) in last
                    .iter()
                    .filter_map(|owner| self.targets.get(*owner))
                    .filter_map(|target| target.basis.as_ref().map(|basis| (target, basis)))
                {
                    witnesses.push(VariantWitness {
                        position: chess::position_id(board),
                        movement: movement.clone(),
                        variant: target.id.clone(),
                        base: target.base.clone(),
                        basis: basis.clone(),
                    });
                }
                if let Some(rule) = rule {
                    for (reply, contributors) in &rule.authored {
                        if reply != &movement {
                            mismatched.extend(contributors);
                        }
                    }
                }
            }
            Ok(())
        })?;
        let fen = chess::fen(&chess::board_at(route, route.moves.len())?);
        reached.extend(
            self.variant_witnesses
                .get(chess::position_key(&fen))
                .into_iter()
                .flatten()
                .copied(),
        );
        active.retain(|owner| {
            !self.targets[*owner].variant || reached.contains(owner) && !mismatched.contains(owner)
        });
        if let Some(rule) = self.rules.get(chess::position_key(&fen)) {
            active.retain(|owner| {
                !rule.held.contains(owner)
                    && !rule
                        .authored
                        .values()
                        .any(|contributors| contributors.contains(owner))
            });
        }
        last.retain(|owner| active.contains(owner));
        let default = if last.len() == 1 {
            self.targets
                .get(*last.first().unwrap())
                .map(|target| target.id.clone())
        } else {
            None
        };
        Ok((active.into_iter().collect(), default, witnesses))
    }
}

#[derive(Default, Deserialize, Serialize)]
pub(super) struct Totals<T> {
    covered: T,
    open: T,
    outside: T,
    ended: T,
    unresolved: T,
}

#[derive(Default, Serialize)]
struct Observed {
    #[serde(flatten)]
    totals: Totals<u64>,
    #[serde(skip)]
    exposure: f64,
    deviated: u64,
    total: u64,
}

#[derive(Default)]
pub(super) struct Archive {
    totals: BTreeMap<String, Observed>,
    evidence: EvidenceSet,
}

#[derive(Deserialize)]
pub(super) struct ModelReport {
    model: String,
    sides: BTreeMap<String, Forecast>,
}

impl ModelReport {
    pub(super) fn decode(bytes: &[u8]) -> Result<BTreeMap<String, Forecast>> {
        let report: Self = serde_json::from_slice(bytes)?;
        ensure!(
            report.model == super::CURRENT_MODEL
                && report.sides.len() == 2
                && report.sides.contains_key("white")
                && report.sides.contains_key("black"),
            "Unexpected combined coverage model report"
        );
        let mut sides = BTreeMap::new();
        for (color, forecast) in report.sides {
            if forecast.valid_for(&color) {
                sides.insert(color, forecast);
            } else {
                eprintln!("Priority Gaps Maia rejected an invalid {color} report");
            }
        }
        ensure!(
            !sides.is_empty(),
            "Maia returned no valid coverage evidence"
        );
        Ok(sides)
    }
}

#[derive(Deserialize)]
pub(super) struct Forecast {
    totals: Totals<f64>,
    gaps: Vec<Predicted>,
}

impl Forecast {
    fn valid_for(&self, color: &str) -> bool {
        let totals = &self.totals;
        let mass = [
            totals.covered,
            totals.open,
            totals.outside,
            totals.ended,
            totals.unresolved,
        ];
        let valid_probability = |p: f64| p.is_finite() && (0.0..=1.0 + 1e-8).contains(&p);
        if self.gaps.len() > 3000
            || !mass.into_iter().all(valid_probability)
            || (mass.into_iter().sum::<f64>() - 1.0).abs() > 1e-8
            || (self.gaps.iter().map(|gap| gap.probability).sum::<f64>() - totals.open).abs() > 1e-8
        {
            return false;
        }
        self.gaps.iter().all(|gap| {
            if gap.moves.len() >= 20 || !valid_probability(gap.probability) {
                return false;
            }
            let mut board = Chess::default();
            for movement in &gap.moves {
                let Ok(movement) = chess::parse_move(&board, movement) else {
                    return false;
                };
                board.play_unchecked(movement);
            }
            chess::color_name(board.turn()) == color
                && chess::within_learner_horizon(&board, board.turn(), PRIORITY_HORIZON)
        })
    }
}

#[derive(Deserialize)]
struct Predicted {
    moves: Vec<String>,
    probability: f64,
}

#[derive(Default)]
struct Evidence {
    maia: Option<f64>,
    games: u64,
    weighted: f64,
    last_played: Option<chrono::NaiveDate>,
    route: Option<chess::Route>,
    proof: Option<BTreeSet<String>>,
}

#[derive(Default)]
struct EvidenceSet {
    gaps: BTreeMap<(String, String), Evidence>,
    proof_positions: usize,
}

#[derive(Clone, Copy)]
struct Encounter {
    day: chrono::NaiveDate,
    weight: f64,
}

impl Encounter {
    fn new(today: chrono::NaiveDate, day: chrono::NaiveDate) -> Self {
        let age = (today - day).num_days();
        Self {
            day,
            weight: 2f64.powf(-(age as f64) / 7.),
        }
    }
}

enum Contribution {
    Game(Encounter, bool),
    Forecast(f64),
}

impl EvidenceSet {
    fn contributes(
        &mut self,
        color: &str,
        position: String,
        moves: Vec<String>,
        contribution: Contribution,
        proof: Vec<String>,
    ) -> Result<()> {
        let may_add = self.gaps.len() < MAX_ROWS;
        let gap = match self.gaps.entry((color.into(), position)) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                ensure!(may_add, optional_read::Unavailable);
                entry.insert(Evidence {
                    proof: Some(BTreeSet::new()),
                    ..Default::default()
                })
            }
        };
        match contribution {
            Contribution::Forecast(probability) => {
                ensure!(
                    probability.is_finite() && (0. ..=1.).contains(&probability),
                    optional_read::Unavailable
                );
                *gap.maia.get_or_insert(0.) += probability;
            }
            Contribution::Game(encounter, opponent_first) => {
                gap.games += 1;
                if opponent_first {
                    gap.weighted += encounter.weight;
                }
                gap.last_played = gap.last_played.max(Some(encounter.day));
            }
        }
        if gap
            .route
            .as_ref()
            .is_none_or(|route| (moves.len(), &moves) < (route.moves.len(), &route.moves))
        {
            gap.route = Some(chess::Route {
                fen: STARTING_FEN.into(),
                moves,
            });
        }
        if let Some(known) = &mut gap.proof {
            for position in proof {
                if known.contains(&position) {
                    continue;
                }
                if known.len() == MAX_ROW_PROOF_POSITIONS
                    || self.proof_positions == MAX_PROOF_POSITIONS
                {
                    // This row can never recover its omitted contribution.
                    self.proof_positions -= known.len();
                    gap.proof = None;
                    break;
                }
                known.insert(position);
                self.proof_positions += 1;
            }
        }
        Ok(())
    }
}

impl Archive {
    fn observe(
        &mut self,
        side: &Side,
        game: &crate::game_ir::Mainline,
        encounter: Encounter,
        book: &crate::opening_book::Book,
        stopped: &dyn Fn() -> bool,
    ) -> Result<()> {
        if game.start() != STARTING_FEN {
            return Ok(());
        }
        let count = self.totals.entry(side.color.clone()).or_default();
        ensure!(count.total < MAX_GAMES, optional_read::Unavailable);
        count.total += 1;
        count.exposure += encounter.weight;
        let learner = if side.color == "white" {
            Color::White
        } else {
            Color::Black
        };
        let mut board = Chess::default();
        let mut active: Contributors = (0..side.target_count).collect();
        let mut route = Vec::new();
        let mut proof = Vec::new();
        let mut previous = Contributors::new();
        let mut declined = false;
        use crate::opening_book::CoverageDeparture;
        let departure = book.coverage_departure(&board, learner, game.moves().take(20));
        for next in game.moves().map(Some).chain(std::iter::once(None)).take(20) {
            ensure!(!stopped(), optional_read::Unavailable);
            let opponent_first = matches!(&departure, Some(CoverageDeparture::Opponent { ply, .. }) if *ply < route.len());
            // The game can stop immediately after the opponent creates a gap.
            if next.is_none()
                && (!opponent_first || board.turn() != learner || board.is_game_over())
            {
                break;
            }
            let fen = chess::fen(&board);
            let position = chess::position_id(&board);
            let rule = side.rules.get(chess::position_key(&fen));
            let marked = next.as_ref().and_then(|m| rule?.excluded.get(m));
            if marked.is_some_and(|marked| marked.cuts(&active)) {
                count.totals.outside += 1;
                return Ok(());
            }
            let mut setup = Contributors::new();
            if board.turn() == learner {
                let follows_setup = if let Some(CoverageDeparture::Opponent { setup: history, .. }) = &departure
                    && let Some(owners) = history.get(&route.len())
                {
                    setup.extend(active.iter().copied().filter(|&id| {
                        owners.contains(&side.targets[id].id)
                            && marked.is_none_or(|mark| !mark.targets.contains(&id))
                    }));
                    true
                } else {
                    false
                };
                let has_reply = rule.is_some_and(|rule| {
                    rule
                        .authored
                        .keys()
                        .any(|reply| rule.live_reply(reply, &active))
                });
                if !has_reply {
                    if rule.is_some_and(|rule| !rule.held.is_disjoint(&active)) {
                        count.totals.unresolved += 1;
                        return Ok(());
                    }
                    if declined {
                        count.totals.outside += 1;
                        return Ok(());
                    }
                    if follows_setup {
                        if setup.is_empty() {
                            count.totals.outside += 1;
                            return Ok(());
                        }
                    } else if matches!(departure, Some(CoverageDeparture::LearnerMiss)) {
                        count.deviated += 1;
                        return Ok(());
                    } else {
                        count.totals.open += 1;
                        self.evidence.contributes(
                            &side.color,
                            position,
                            route,
                            Contribution::Game(encounter, opponent_first),
                            proof,
                        )?;
                        return Ok(());
                    }
                }
                let Some(movement) = &next else { break };
                if has_reply && !rule.is_some_and(|rule| rule.live_reply(movement, &active))
                {
                    count.deviated += 1;
                    return Ok(());
                }
                if board.fullmoves().get() == side.through {
                    count.totals.covered += 1;
                    return Ok(());
                }
            }
            let Some(movement) = next else { break };
            if let Some(marked) = marked {
                active.retain(|target| !marked.targets.contains(target));
            }
            // A surviving transposed reply still wins over a declined gap.
            if board.turn() == learner {
                // A fully excluded authored move can still be setup in another line.
                previous = setup;
                if let Some(owners) = rule.and_then(|rule| rule.authored.get(&movement)) {
                    previous.extend(owners.intersection(&active).copied());
                }
            } else {
                declined = marked.is_some_and(|mark| mark.cuts(&previous));
            }
            proof.push(position);
            board.play_unchecked(chess::parse_move(&board, &movement)?);
            route.push(movement);
        }
        count.totals.ended += 1;
        Ok(())
    }
}

pub(super) fn archive(
    db: &mut Connection,
    sides: &[Side],
    day: &str,
    through: i64,
    archive_revision: i64,
    book: &crate::opening_book::Book,
    stopped: &dyn Fn() -> bool,
) -> Result<Archive> {
    let day_date = chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d")?;
    let floor = (day_date - chrono::Days::new(29)).to_string();
    let mut archive = Archive::default();
    let mut window = games::CoverageWindow::recent(day_date, through);
    for _ in 0..8192 {
        ensure!(!stopped(), optional_read::Unavailable);
        let tx = db.transaction()?;
        ensure!(
            games::coverage_archive_revision(&tx)? == archive_revision,
            catalog::Stale
        );
        let page = games::coverage_archive_page(&tx, &window)?;
        let Some(last) = page.last() else {
            return Ok(archive);
        };
        window.advance(last);
        for row in page {
            let Some(played) = games::pattern_day(&tx, &row.id)? else {
                continue;
            };
            if played < floor || played.as_str() > day {
                continue;
            }
            let Some(side) = sides.iter().find(|side| side.color == row.color) else {
                continue;
            };
            let (game, color) = games::book_game(&tx, &row.id)?;
            ensure!(chess::color_name(color) == row.color, catalog::Stale);
            archive.observe(
                side,
                &game,
                Encounter::new(day_date, played.parse()?),
                book,
                stopped,
            )?;
        }
    }
    Err(optional_read::Unavailable.into())
}

pub(super) struct GapEvidence {
    pub position: String,
    pub color: String,
    pub maia: Option<f64>,
    pub encounters: Option<u64>,
    pub weighted: f64,
    pub exposure: f64,
    pub last_played: Option<chrono::NaiveDate>,
    pub games: Option<u64>,
    pub forecast_incomplete: bool,
    pub proof: Option<BTreeSet<String>>,
    pub route: chess::Route,
    pub destinations: Vec<usize>,
    pub destination: Option<String>,
    pub variant_witnesses: Vec<VariantWitness>,
}

#[derive(Serialize)]
pub(super) struct SideSummary {
    color: String,
    maia: Option<Totals<f64>>,
    games: Option<Observed>,
    targets: Vec<Target>,
}

pub(super) fn projection(
    sides: Vec<Side>,
    mut model: Option<BTreeMap<String, Forecast>>,
    mut archive: Option<Archive>,
    stopped: &dyn Fn() -> bool,
) -> Result<(Vec<GapEvidence>, Vec<SideSummary>)> {
    ensure!(
        model.is_some()
            || archive
                .as_ref()
                .is_some_and(|archive| !archive.totals.is_empty()),
        optional_read::Unavailable
    );
    let mut evidence = archive
        .as_mut()
        .map(|archive| std::mem::take(&mut archive.evidence))
        .unwrap_or_default();
    // The archive joins before model paths acquire any proof positions.
    // Both sources contribute to the same sets and retained-position budget.
    for side in &sides {
        if let Some(forecast) = model.as_mut().and_then(|model| model.get_mut(&side.color)) {
            ensure!(forecast.gaps.len() <= 3000, optional_read::Unavailable);
            for gap in std::mem::take(&mut forecast.gaps) {
                ensure!(
                    !stopped() && gap.moves.len() < 20,
                    optional_read::Unavailable
                );
                let mut board = Chess::default();
                let mut proof = Vec::new();
                for movement in &gap.moves {
                    proof.push(chess::position_id(&board));
                    board.play_unchecked(chess::parse_move(&board, movement)?);
                }
                evidence.contributes(
                    &side.color,
                    chess::position_id(&board),
                    gap.moves,
                    Contribution::Forecast(gap.probability),
                    proof,
                )?;
            }
        }
    }

    let mut rows = Vec::new();
    let mut summary = Vec::new();
    let mut witness_bytes_left = MAX_OUTPUT_BYTES;
    for side in sides {
        let maia = model
            .as_mut()
            .and_then(|model| model.remove(&side.color))
            .map(|forecast| forecast.totals);
        let observed = archive
            .as_mut()
            .map(|archive| archive.totals.remove(&side.color).unwrap_or_default());
        let games = observed.as_ref().map(|observed| observed.total);
        let forecast_complete = maia.as_ref().is_some_and(|totals| totals.unresolved < 1e-8);
        let forecast_incomplete = maia.as_ref().is_some_and(|totals| totals.unresolved > 1e-8);
        for ((_, position), gap) in evidence
            .gaps
            .extract_if(.., |(color, _), _| color == &side.color)
        {
            ensure!(!stopped(), optional_read::Unavailable);
            let route = gap.route.expect("a contributing gap has a route");
            let (destinations, destination, variant_witnesses) = side.destinations(&route)?;
            // Bound retained evidence during construction, before staging checks
            // the complete encoded rows against the same limit.
            if !variant_witnesses.is_empty() {
                witness_bytes_left = witness_bytes_left
                    .checked_sub(serde_json::to_vec(&variant_witnesses)?.len())
                    .ok_or(optional_read::Unavailable)?;
            }
            rows.push(GapEvidence {
                position,
                color: side.color.clone(),
                maia: gap
                    .maia
                    .map(|mass| mass.min(1.))
                    .or_else(|| forecast_complete.then_some(0.)),
                encounters: games.map(|_| gap.games),
                weighted: gap.weighted,
                exposure: observed.as_ref().map_or(0., |o| o.exposure),
                last_played: gap.last_played,
                games,
                forecast_incomplete,
                proof: gap.proof,
                route,
                destinations,
                destination,
                variant_witnesses,
            });
        }
        summary.push(SideSummary {
            color: side.color,
            maia,
            games: observed,
            targets: side.targets,
        });
    }
    Ok((rows, summary))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn save(
        db: &Connection,
        label: &str,
        pgn: &str,
        color: &str,
        start_at: usize,
        target: Option<&str>,
    ) -> Result<String> {
        catalog::save_opening(
            db,
            &catalog::OpeningInput {
                name: label.into(),
                color: color.into(),
                route: chess::parse_gap_pgn(pgn)?.main,
                start_at,
            },
            target,
        )
    }

    fn black(db: &Connection) -> Result<Side> {
        capture(db, &|| false)?
            .into_iter()
            .find(|side| side.color == "black")
            .ok_or_else(|| anyhow::anyhow!("Missing Black coverage"))
    }

    fn today() -> Encounter {
        let day = chrono::NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
        Encounter::new(day, day)
    }

    fn archive_game(db: &Connection, route: &str, day: &str, opponent: &str) -> Result<()> {
        let game = format!(
            "[White \"{opponent}\"]\n[Black \"Learner\"]\n[Date \"{}\"]\n[Result \"1-0\"]\n\n{route} 1-0",
            day.replace('-', ".")
        );
        let parsed = chess::parse_pgn(&game, false, 1)?.remove(0);
        let candidate = games::archive_game(parsed?, "Learner")?;
        ensure!(matches!(
            games::accept_game(db, &candidate)?,
            games::Acceptance::Added(_)
        ));
        Ok(())
    }

    #[test]
    fn published_union_skips_the_slav_e4_gap_and_counts_each_recent_game_once() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("union.sqlite");
        let db = crate::Database::init(&path)?;
        let slav = save(&db, "Slav", "1. d4 d5 2. c4 c6", "black", 3, None)?;
        let sicilian = save(&db, "Sicilian", "1. e4 c5 2. Nf3 d6", "black", 1, None)?;
        save(
            &db,
            "Duplicate Sicilian",
            "1. e4 c5 2. Nf3 d6",
            "black",
            1,
            None,
        )?;
        db.execute(
            "INSERT INTO opening_variant(id,base,color,name) VALUES('linked',?1,'black','Linked')",
            [&sicilian],
        )?;
        archive_game(&db, "1. e4 c5 2. Nc3 Nc6", "2026-12-10", "First")?;
        archive_game(&db, "1. e4 c5 2. Nc3 g6", "2026-11-11", "Second")?;
        archive_game(&db, "1. e4 c5 2. Nc3 Nc6", "2026-11-10", "Old")?;
        archive_game(&db, "1. e4 e5", "2026-12-10", "Deviation")?;
        archive_game(&db, "1. e4 c5 2. Nf3", "2026-12-10", "Ended")?;

        // An irrelevant name and private Study state are outside the replay's inputs.
        db.execute("UPDATE games SET white='Renamed' WHERE white='First'", [])?;
        let side = black(&db)?;
        let through = games::pattern_high_water(&db)?;
        let revision = games::coverage_archive_revision(&db)?;
        save(&db, "Unrelated White", "1. Nf3", "white", 0, None)?;
        let book = &crate::opening_book::Book::capture_for_coverage(&db, &|| false)?;
        let mut archive_db = crate::Database::open(&path)?;
        archive_db.authorizer(Some(|context: rusqlite::hooks::AuthContext<'_>| {
            use rusqlite::hooks::{AuthAction, Authorization};
            match context.action {
                AuthAction::Read {
                    table_name: "coverage_game_revision",
                    column_name: "singleton" | "revision",
                    ..
                }
                | AuthAction::Read {
                    table_name: "games",
                    column_name:
                        "ordinal" | "id" | "learner_color" | "occurrence" | "played_on" | "game_ir",
                    ..
                } => Authorization::Allow,
                AuthAction::Read { .. }
                | AuthAction::Insert { .. }
                | AuthAction::Delete { .. }
                | AuthAction::Update { .. } => Authorization::Deny,
                _ => Authorization::Allow,
            }
        }));
        assert!(crate::opening_book::revision(&archive_db).is_err());
        let observed = archive(
            &mut archive_db,
            std::slice::from_ref(&side),
            "2026-12-10",
            through,
            revision,
            book,
            &|| false,
        )?;
        archive_game(&db, "1. e4 c5 2. Nc3 e6", "2026-12-10", "New arrival")?;
        assert!(matches!(
            archive(
                &mut archive_db,
                std::slice::from_ref(&side),
                "2026-12-10",
                through,
                revision,
                book,
                &|| false,
            ),
            Err(error) if error.is::<catalog::Stale>()
        ));
        let (rows, summary) = projection(vec![side], None, Some(observed), &|| false)?;
        assert_eq!(rows.len(), 1);
        let expected = chess::parse_gap_pgn("1. e4 c5 2. Nc3")?.main;
        assert_eq!(
            rows[0].position,
            chess::position_id(&chess::board_at(&expected, 3)?)
        );
        assert_eq!(rows[0].encounters, Some(2));
        assert_eq!(rows[0].games, Some(4));
        assert_eq!(rows[0].last_played, Some(today().day));
        assert!((rows[0].weighted - (1. + 2f64.powf(-29. / 7.))).abs() < 1e-10);
        assert!((rows[0].exposure - rows[0].weighted - 2.).abs() < 1e-10);
        assert_eq!(
            serde_json::to_value(&summary[0])?["games"],
            json!({"covered":0,"open":2,"outside":0,"ended":1,"unresolved":0,"deviated":1,"total":4})
        );

        let d4 = chess::parse_gap_pgn("1. d4")?.main;
        let side = black(&db)?;
        let mut observed = Archive::default();
        let played = chess::parse_gap_pgn("1. d4 d5")?.main;
        observed.observe(
            &side,
            &crate::game_ir::Mainline::validate(&played)?,
            today(),
            &Default::default(),
            &|| false,
        )?;
        assert_eq!(
            observed.evidence.gaps.len(),
            1,
            "a lead-in is not an authored learner reply"
        );
        assert_eq!(
            observed.evidence.gaps.keys().next().unwrap().1,
            chess::position_id(&chess::board_at(&d4, 1)?)
        );
        assert!(side.targets.iter().any(|target| target.id == slav));
        Ok(())
    }

    #[test]
    fn recent_departures_include_extensions_and_exclude_later_book_corrections() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = crate::Database::init(&dir.path().join("departures.sqlite"))?;
        let base = save(&db, "Sicilian", "1. e4 c5", "black", 1, None)?;
        save(&db, "Slav", "1. d4 d5 2. c4 c6", "black", 3, None)?;
        db.execute(
            "INSERT INTO opening_variant(id,base,color,name) VALUES('linked',?1,'black','Classical')",
            [&base],
        )?;
        let alternate = opening_variants::Line {
            route: chess::parse_gap_pgn("1. e4 e5")?.main,
            start_at: 1,
            replaces: true,
        };
        opening_variants::insert_line(&db, "linked", &alternate)?;
        let played =
            crate::game_ir::Mainline::validate(&chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6")?.main)?;
        let mut daily = crate::opening_book::Cache::default();
        let verifier = daily.current(&db, crate::opening_book::game_revision(&db)?, &|| false)?;
        assert!(matches!(
            verifier.evaluate(&played, Color::Black, &|| false)?,
            crate::opening_book::Decision::NoMiss { .. }
        ));
        let old = games::coverage_archive_revision(&db)?;
        archive_game(&db, "1. e4 e5 2. Nf3 Nc6", "2026-11-19", "Linked")?;
        archive_game(&db, "1. e4 c5 2. Nc3", "2026-12-10", "Today")?;
        archive_game(&db, "1. d4 d5 2. Nf3 Nf6", "2026-11-26", "Setup")?;
        archive_game(&db, "1. e4 c5 2. Nf3 d6", "2026-12-03", "Last week")?;
        archive_game(&db, "1. d4 d5 2. c4 e6", "2026-12-10", "Correction")?;
        let revision = games::coverage_archive_revision(&db)?;
        assert_eq!(revision, old + 5);
        let side = black(&db)?;
        let book = &crate::opening_book::Book::capture_for_coverage(&db, &|| false)?;
        let correction = chess::parse_gap_pgn("1. d4 d5 2. c4 e6")?.main;
        assert!(matches!(
            book.evaluate(
                &crate::game_ir::Mainline::validate(&correction)?,
                Color::Black,
                &|| false
            )?,
            crate::opening_book::Decision::Miss { ply: 3, .. }
        ));
        let mut followed = Archive::default();
        let line = chess::parse_gap_pgn("1. d4 d5 2. c4 c6")?.main;
        followed.observe(
            &side,
            &crate::game_ir::Mainline::validate(&line)?,
            today(),
            book,
            &|| false,
        )?;
        assert_eq!(followed.evidence.gaps.len(), 1);
        let fallback = followed.evidence.gaps.values().next().unwrap();
        assert_eq!(fallback.games, 1);
        assert_eq!(fallback.weighted, 0.);
        let through = games::pattern_high_water(&db)?;
        let observed = archive(
            &mut db,
            std::slice::from_ref(&side),
            "2026-12-10",
            through,
            revision,
            book,
            &|| false,
        )?;
        assert_eq!(observed.totals["black"].deviated, 1);
        let (mut gaps, _) = projection(vec![side], None, Some(observed), &|| false)?;
        gaps.sort_by_key(|g| g.last_played);
        assert_eq!(gaps.len(), 4);
        let linked = gaps.remove(0);
        assert_eq!(linked.weighted, 0.125);
        assert_eq!(
            linked.route.moves,
            chess::parse_gap_pgn("1. e4 e5 2. Nf3")?.main.moves
        );
        revalidate(
            &db,
            "black",
            &linked.route,
            &linked.position,
            &linked.variant_witnesses,
            &|| false,
        )?;
        assert_eq!(gaps[0].weighted, 0.25);
        assert_eq!(
            gaps[0].route.moves,
            chess::parse_gap_pgn("1. d4 d5 2. Nf3")?.main.moves
        );
        revalidate(
            &db,
            "black",
            &gaps[0].route,
            &gaps[0].position,
            &[],
            &|| false,
        )?;
        assert_eq!(gaps[1].weighted, 0.5);
        assert_eq!(gaps[2].weighted, 1.);
        assert_eq!(gaps[2].exposure, 2.875);
        assert_eq!(gaps[2].last_played, Some(today().day));

        let white = save(&db, "Knight", "1. Nf3 d5 2. g3", "white", 0, None)?;
        let retained = "1. Nf3 Nf6 2. d4 d5 3. g3 e6 4. Bg2";
        save(&db, "Fianchetto", retained, "white", 0, Some(&white))?;
        db.execute(
            "INSERT INTO opening_variant(id,base,color,name) VALUES('rejoin',?1,'white','Rejoin')",
            [&white],
        )?;
        opening_variants::insert_line(
            &db,
            "rejoin",
            &opening_variants::Line {
                route: chess::parse_gap_pgn("1. Nf3 d5 2. d4 Nf6 3. g3")?.main,
                start_at: 2,
                replaces: true,
            },
        )?;
        let game = crate::game_ir::Mainline::validate(
            &chess::parse_gap_pgn("1. Nf3 d5 2. d4 Nf6 3. g3 e6 4. Bh3")?.main,
        )?;
        let mut daily = crate::opening_book::Cache::default();
        let verifier = daily.current(&db, crate::opening_book::game_revision(&db)?, &|| false)?;
        let crate::opening_book::Decision::Miss {
            route, target, ply, ..
        } = verifier.evaluate(&game, Color::White, &|| false)?
        else {
            anyhow::bail!("expected inherited correction after variant reentry");
        };
        assert_eq!(ply, 6);
        assert_eq!(target.expected_uci, "f1g2");
        let published: String = db.query_row(
            "SELECT route FROM active_opening_routes WHERE id=?1 AND repertoire_id=?2",
            (&route.line, &white),
            |row| row.get(0),
        )?;
        let published: chess::Route = serde_json::from_str(&published)?;
        assert_eq!(route.moves, chess::parse_gap_pgn(retained)?.main.moves);
        assert!(published.moves.starts_with(&route.moves));
        assert_eq!(
            route.root,
            chess::position_id(&chess::position(&published.fen)?)
        );
        let book = crate::opening_book::Book::capture_for_coverage(&db, &|| false)?;
        assert!(matches!(
            book.coverage_departure(&Chess::default(), Color::White, game.moves().take(20)),
            Some(crate::opening_book::CoverageDeparture::LearnerMiss)
        ));
        let mut archive = Archive::default();
        let side = capture(&db, &|| false)?.remove(0);
        archive.observe(&side, &game, today(), &book, &|| false)?;
        assert_eq!(archive.totals["white"].deviated, 1);
        assert!(archive.evidence.gaps.is_empty());

        // A hold before the shared position affects the canonical approach,
        // not a linked move order that never reached that decision.
        let canonical = chess::parse_gap_pgn(retained)?.main;
        let held = chess::position_id(&chess::board_at(&canonical, 2)?);
        let bypass = chess::parse_gap_pgn("1. Nf3 d5 2. d4 Nf6 3. g3 e6 4. Bg2 c5")?.main;
        assert_ne!(held, chess::position_id(&chess::board_at(&bypass, 2)?));
        let hold = |value: bool| -> Result<()> {
            assert_eq!(db.execute(
                "UPDATE opening_catalog_reply SET quarantined=?1 WHERE card IN
                 (SELECT id FROM current_opening_cards WHERE repertoire_id=?2 AND position_id=?3)",
                (value, &white, &held),
            )?, 1);
            Ok(())
        };
        hold(true)?;
        let shared = opening_variants::resolve(&db, &white, "white", "rejoin", &|| false)?;
        let entry = chess::position_id(&chess::board_at(&bypass, 4)?);
        assert!(shared.shared_fen(&entry).is_some());
        let mut fresh = crate::opening_book::Cache::default();
        let verifier = fresh.current(&db, crate::opening_book::game_revision(&db)?, &|| false)?;
        assert!(matches!(
            verifier.evaluate(&game, Color::White, &|| false)?,
            crate::opening_book::Decision::Miss { ply: 6, .. }
        ));
        let canonical_miss = crate::game_ir::Mainline::validate(
            &chess::parse_gap_pgn("1. Nf3 Nf6 2. d4 d5 3. g3 e6 4. Bh3")?.main,
        )?;
        assert!(matches!(
            verifier.evaluate(&canonical_miss, Color::White, &|| false)?,
            crate::opening_book::Decision::Miss { ply: 6, .. }
        ));
        let held_book = crate::opening_book::Book::capture_for_coverage(&db, &|| false)?;
        let held_side = capture(&db, &|| false)?.remove(0);
        let mut observed = Archive::default();
        for path in [&canonical, &bypass] {
            let played = crate::game_ir::Mainline::validate(path)?;
            observed.observe(&held_side, &played, today(), &held_book, &|| false)?;
        }
        assert_eq!(observed.totals["white"].totals.unresolved, 1);
        let gap = observed.evidence.gaps.values().next().unwrap();
        assert_eq!(gap.route.as_ref().unwrap().moves, bypass.moves);
        assert_eq!(gap.weighted, 1.);
        hold(false)?;
        // Reaching a held reply after the reentry still stops Coverage.
        assert_eq!(db.execute(
            "UPDATE opening_catalog_reply SET quarantined=1 WHERE card IN
             (SELECT id FROM current_opening_cards WHERE repertoire_id=?1 AND answers=json_array('f1g2'))",
            [&white],
        )?, 1);
        let held_book = crate::opening_book::Book::capture_for_coverage(&db, &|| false)?;
        let held_side = capture(&db, &|| false)?.remove(0);
        let mut observed = Archive::default();
        let played = crate::game_ir::Mainline::validate(&bypass)?;
        observed.observe(&held_side, &played, today(), &held_book, &|| false)?;
        assert_eq!(observed.totals["white"].totals.unresolved, 1);
        assert!(observed.evidence.gaps.is_empty());
        db.execute(
            "UPDATE opening_catalog_reply SET quarantined=0 WHERE card IN
             (SELECT id FROM current_opening_cards WHERE repertoire_id=?1 AND answers=json_array('f1g2'))",
            [&white],
        )?;

        // The same reentry can reach another linked reply, saved via the
        // base move order. Neither the replacement nor its tail is a miss.
        opening_variants::insert_line(
            &db,
            "rejoin",
            &opening_variants::Line {
                route: chess::parse_gap_pgn("1. Nf3 Nf6 2. d4 d5 3. g3 e6 4. Bh3")?.main,
                start_at: 6,
                replaces: true,
            },
        )?;
        opening_variants::insert_line(
            &db,
            "rejoin",
            &opening_variants::Line {
                route: chess::parse_gap_pgn("1. Nf3 Nf6 2. d4 d5 3. g3 e6 4. Bh3 c5 5. O-O")?.main,
                start_at: 8,
                replaces: false,
            },
        )?;
        let verifier = daily.current(&db, crate::opening_book::game_revision(&db)?, &|| false)?;
        let book = crate::opening_book::Book::capture_for_coverage(&db, &|| false)?;
        let side = capture(&db, &|| false)?.remove(0);
        for (pgn, expected_ply) in [
            ("1. Nf3 d5 2. d4 Nf6 3. g3 e6 4. Bh3 b6", 7),
            ("1. Nf3 d5 2. d4 Nf6 3. g3 e6 4. Bh3 c5 5. O-O b6", 9),
        ] {
            let route = chess::parse_gap_pgn(pgn)?.main;
            let game = crate::game_ir::Mainline::validate(&route)?;
            assert!(matches!(
                verifier.evaluate(&game, Color::White, &|| false)?,
                crate::opening_book::Decision::NoMiss { .. }
            ));
            assert!(matches!(
                book.coverage_departure(&Chess::default(), Color::White, game.moves().take(20)),
                Some(crate::opening_book::CoverageDeparture::Opponent { ply, .. }) if ply == expected_ply
            ));
            let mut observed = Archive::default();
            observed.observe(&side, &game, today(), &book, &|| false)?;
            let gap = observed.evidence.gaps.values().next().unwrap();
            assert_eq!(gap.weighted, 1.);
            assert_eq!(gap.route.as_ref().unwrap().moves, route.moves);
        }
        // After the second override the game rejoins yet another retained
        // path. The correction must use that path, even on the first move order.
        let second_base = "1. Nf3 Nf6 2. d4 d5 3. g3 c5 4. Bh3 e6 5. O-O Nc6 6. c3";
        save(&db, "Second reentry", second_base, "white", 0, Some(&white))?;
        opening_variants::insert_line(
            &db,
            "rejoin",
            &opening_variants::Line {
                route: chess::parse_gap_pgn("1. Nf3 Nf6 2. d4 d5 3. g3 e6 4. Bh3 c5")?.main,
                start_at: 6,
                replaces: true,
            },
        )?;
        let game = crate::game_ir::Mainline::validate(
            &chess::parse_gap_pgn("1. Nf3 d5 2. d4 Nf6 3. g3 e6 4. Bh3 c5 5. O-O Nc6 6. c4")?.main,
        )?;
        let verifier = daily.current(&db, crate::opening_book::game_revision(&db)?, &|| false)?;
        let crate::opening_book::Decision::Miss { route, ply: 10, .. } =
            verifier.evaluate(&game, Color::White, &|| false)?
        else {
            anyhow::bail!("expected inherited correction after two linked reentries");
        };
        assert_eq!(route.moves, chess::parse_gap_pgn(second_base)?.main.moves);
        let book = crate::opening_book::Book::capture_for_coverage(&db, &|| false)?;
        assert!(matches!(
            book.coverage_departure(&Chess::default(), Color::White, game.moves().take(20)),
            Some(crate::opening_book::CoverageDeparture::LearnerMiss)
        ));
        Ok(())
    }

    #[test]
    fn linked_reentry_keeps_inherited_setup_until_opponent_departure() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = crate::Database::init(&dir.path().join("inherited-setup.sqlite"))?;
        let base = save(&db, "Knight", "1. Nf3 d5 2. g3", "white", 0, None)?;
        save(
            &db,
            "Fianchetto",
            "1. Nf3 Nf6 2. d4 d5 3. g3 e6 4. Bg2",
            "white",
            6,
            Some(&base),
        )?;
        db.execute(
            "INSERT INTO opening_variant(id,base,color,name) VALUES('linked',?1,'white','Linked')",
            [&base],
        )?;
        opening_variants::insert_line(
            &db,
            "linked",
            &opening_variants::Line {
                route: chess::parse_gap_pgn("1. Nf3 d5 2. d4 Nf6 3. g3")?.main,
                start_at: 2,
                replaces: true,
            },
        )?;
        let route = chess::parse_gap_pgn("1. Nf3 d5 2. d4 Nf6 3. g3 c5")?.main;
        let game = crate::game_ir::Mainline::validate(&route)?;
        let replay = || -> Result<(Side, Archive)> {
            let book = crate::opening_book::Book::capture_for_coverage(&db, &|| false)?;
            let side = capture(&db, &|| false)?.remove(0);
            let mut observed = Archive::default();
            observed.observe(&side, &game, today(), &book, &|| false)?;
            Ok((side, observed))
        };
        let (side, observed) = replay()?;
        let (gaps, _) = projection(vec![side], None, Some(observed), &|| false)?;
        assert_eq!(gaps.len(), 1);
        let gap = &gaps[0];
        assert_eq!(gap.route, route);
        assert_eq!(gap.weighted, 1.);
        save(&db, "Unrelated", "1. e4", "white", 0, None)?;
        assert!(
            revalidate(
                &db,
                "white",
                &route,
                &gap.position,
                &gap.variant_witnesses,
                &|| false
            )
            .unwrap_err()
            .is::<catalog::Stale>()
        );
        let mut prefix = route.clone();
        let movement = prefix.moves.pop().unwrap();
        db.execute(
            "INSERT INTO coverage_exclusion VALUES('white',?1,?2,'linked',?3,1,1)",
            (
                chess::position_id(&chess::board_at(&prefix, prefix.moves.len())?),
                movement,
                serde_json::to_string(&prefix)?,
            ),
        )?;
        let (_, marked) = replay()?;
        assert_eq!(marked.totals["white"].totals.outside, 1);
        assert!(marked.evidence.gaps.is_empty());
        Ok(())
    }

    #[test]
    fn scoped_opponent_mark_follows_the_surviving_setup() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = crate::Database::init(&dir.path().join("setup-mark.sqlite"))?;
        let knight = save(&db, "Knight", "1. Nf3", "white", 0, None)?;
        let setup = save(&db, "Setup", "1. Nf3 d5 2. g3", "white", 2, None)?;
        save(&db, "Other", "1. e4 e5 2. Nf3", "white", 2, None)?;
        let route = chess::parse_gap_pgn("1. Nf3 c5")?.main;
        let game = crate::game_ir::Mainline::validate(&route)?;
        let book = crate::opening_book::Book::capture_for_coverage(&db, &|| false)?;
        // Both the authored reply and the exact setup supply Nf3. Declining
        // c5 for just the authored reply leaves the setup eligible.
        let mut lead = route.clone();
        lead.moves.pop();
        db.execute(
            "INSERT INTO coverage_exclusion VALUES('white',?1,'c7c5',?2,?3,1,1)",
            (
                chess::position_id(&chess::board_at(&lead, 1)?),
                &knight,
                serde_json::to_string(&lead)?,
            ),
        )?;
        let mut observed = Archive::default();
        let side = capture(&db, &|| false)?.remove(0);
        observed.observe(&side, &game, today(), &book, &|| false)?;
        let gap = observed.evidence.gaps.values().next().unwrap();
        assert_eq!(gap.weighted, 1.);
        let position = chess::position_id(&chess::board_at(&route, 2)?);
        revalidate(&db, "white", &route, &position, &[], &|| false)?;
        db.execute(
            "INSERT INTO coverage_exclusion SELECT color,position,movement,?1,route,1,1 FROM coverage_exclusion WHERE target=?2",
            (&setup, &knight),
        )?;
        let side = capture(&db, &|| false)?.remove(0);
        let mut excluded = Archive::default();
        excluded.observe(&side, &game, today(), &book, &|| false)?;
        assert!(excluded.evidence.gaps.is_empty());
        assert!(revalidate(&db, "white", &route, &position, &[], &|| false).is_err());
        db.execute("DELETE FROM coverage_exclusion", [])?;
        for (ply, target) in [knight, setup].iter().enumerate() {
            let mut prefix = route.clone();
            prefix.moves.truncate(ply);
            db.execute(
                "INSERT INTO coverage_exclusion VALUES('white',?1,?2,?3,?4,1,1)",
                (
                    chess::position_id(&chess::board_at(&route, ply)?),
                    &route.moves[ply],
                    target,
                    serde_json::to_string(&prefix)?,
                ),
            )?;
            let side = capture(&db, &|| false)?.remove(0);
            let mut observed = Archive::default();
            observed.observe(&side, &game, today(), &book, &|| false)?;
            assert_eq!(observed.evidence.gaps.len(), 1 - ply);
            assert_eq!(observed.totals["white"].totals.outside as usize, ply);
        }
        Ok(())
    }

    #[test]
    fn retained_setup_cannot_bypass_a_new_linked_reply() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = crate::Database::init(&dir.path().join("setup-recheck.sqlite"))?;
        save(&db, "Setup", "1. Nf3 d5 2. g3 Nf6 3. Bg2", "white", 4, None)?;
        save(&db, "Knight", "1. Nf3", "white", 0, None)?;
        let base = save(&db, "Queen", "1. d4", "white", 0, None)?;
        let route = chess::parse_gap_pgn("1. Nf3 d5 2. g3 c5")?.main;
        let game = crate::game_ir::Mainline::validate(&route)?;
        let replay = || -> Result<Archive> {
            let side = capture(&db, &|| false)?.remove(0);
            let book = crate::opening_book::Book::capture_for_coverage(&db, &|| false)?;
            let mut observed = Archive::default();
            observed.observe(&side, &game, today(), &book, &|| false)?;
            Ok(observed)
        };
        let observed = replay()?;
        let ((_, position), gap) = observed.evidence.gaps.iter().next().unwrap();
        assert_eq!(gap.weighted, 1.);
        let recheck = || revalidate(&db, "white", &route, position, &[], &|| false);
        recheck()?;
        db.execute(
            "INSERT INTO opening_variant(id,base,color,name) VALUES('alt',?1,'white','Alternate')",
            [&base],
        )?;
        recheck()?;
        opening_variants::insert_line(
            &db,
            "alt",
            &opening_variants::Line {
                route: chess::parse_gap_pgn("1. Nf3 d5 2. d4")?.main,
                start_at: 0,
                replaces: true,
            },
        )?;
        let fresh = replay()?;
        assert_eq!(fresh.totals["white"].deviated, 1);
        assert!(fresh.evidence.gaps.is_empty());
        assert!(recheck().unwrap_err().is::<catalog::Stale>());
        Ok(())
    }

    #[test]
    fn london_gap_tracks_the_repertoires_that_played_nf6() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = crate::Database::init(&dir.path().join("london.sqlite"))?;
        let kid = save(&db, "Indian", "1. d4 Nf6 2. c4 g6", "black", 1, None)?;
        let slav = save(&db, "Slav", "1. d4 d5", "black", 1, None)?;
        let lead = chess::parse_gap_pgn("1. d4 Nf6")?.main;
        let game =
            crate::game_ir::Mainline::validate(&chess::parse_gap_pgn("1. d4 Nf6 2. Bf4 d5")?.main)?;
        let observe = || -> Result<_> {
            let mut archive = Archive::default();
            archive.observe(&black(&db)?, &game, today(), &Default::default(), &|| false)?;
            let t = &archive.totals["black"].totals;
            Ok((t.open, t.outside, t.ended, archive.evidence.gaps.len()))
        };
        let mark = |target: &str| -> Result<()> {
            db.execute(
                "INSERT INTO coverage_exclusion VALUES('black',?1,'c1f4',?2,?3,1,1)",
                (
                    chess::position_id(&chess::board_at(&lead, 2)?),
                    target,
                    serde_json::to_string(&lead)?,
                ),
            )?;
            Ok(())
        };
        mark(&slav)?;
        assert_eq!(observe()?, (1, 0, 0, 1));
        db.execute("DELETE FROM coverage_exclusion WHERE target=?1", [&slav])?;
        mark(&kid)?;
        assert_eq!(observe()?, (0, 1, 0, 0));
        save(&db, "New Indian", "1. d4 Nf6 2. Bf4 d5", "black", 1, None)?;
        assert_eq!(observe()?, (0, 0, 1, 0));
        Ok(())
    }

    #[test]
    fn scoped_mark_cuts_one_contributor_and_global_mark_cuts_the_branch() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = crate::Database::init(&dir.path().join("marks.sqlite"))?;
        let main = save(&db, "King pawn", "1. e4 c5 2. Nf3 d6", "black", 1, None)?;
        let other = save(&db, "Queen pawn", "1. d4 d5", "black", 1, None)?;
        let start = chess::Route {
            fen: STARTING_FEN.into(),
            moves: vec![],
        };
        let position = chess::position_id(&Chess::default());
        let played = crate::game_ir::Mainline::validate(&chess::parse_gap_pgn("1. e4 c5")?.main)?;
        let set = |target: &str| -> Result<()> {
            db.execute(
                "INSERT INTO coverage_exclusion VALUES('black',?1,'e2e4',?2,?3,1,1)",
                (&position, target, serde_json::to_string(&start)?),
            )?;
            Ok(())
        };
        set(&other)?;
        let mut totals = Archive::default();
        totals.observe(&black(&db)?, &played, today(), &Default::default(), &|| {
            false
        })?;
        assert_eq!(
            totals.totals["black"].totals.ended, 1,
            "Sicilian still covers e4"
        );
        db.execute("DELETE FROM coverage_exclusion", [])?;
        set(&main)?;
        db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES('slav-variant',?1,'black','Linked')", [&other])?;
        let route = chess::parse_gap_pgn("1. e4")?.main;
        let side = black(&db)?;
        let (destinations, _, _) = side.destinations(&route)?;
        assert_eq!(
            destinations
                .into_iter()
                .map(|index| side.targets[index].id.as_str())
                .collect::<Vec<_>>(),
            [other.as_str(), "slav-variant"]
        );
        let mut totals = Archive::default();
        totals.observe(&black(&db)?, &played, today(), &Default::default(), &|| {
            false
        })?;
        assert_eq!(
            totals.totals["black"].totals.open, 1,
            "a marked scope may no longer furnish its reply"
        );
        set("")?;
        let mut totals = Archive::default();
        totals.observe(&black(&db)?, &played, today(), &Default::default(), &|| {
            false
        })?;
        assert_eq!(totals.totals["black"].totals.outside, 1);
        assert!(totals.evidence.gaps.is_empty());
        Ok(())
    }

    #[test]
    fn archive_and_model_share_the_live_proof_budget() -> Result<()> {
        // Vary the pawn distances across fourteen independent moves. Each
        // route reaches a distinct White gap after eighteen positions.
        fn route(bits: u16) -> chess::Route {
            let mut moves = Vec::new();
            for (index, file) in ('a'..='h').enumerate() {
                let white_double = file == 'f' || bits & (1 << (2 * index)) != 0;
                let black_double = file == 'f' || bits & (1 << (2 * index + 1)) != 0;
                let white = if white_double { '4' } else { '3' };
                let black = if black_double { '5' } else { '6' };
                moves.push(format!("{file}2{file}{white}"));
                moves.push(format!("{file}7{file}{black}"));
            }
            moves.extend(["g1f3".into(), "g8f6".into()]);
            chess::Route {
                fen: STARTING_FEN.into(),
                moves,
            }
        }

        let mut side = Side {
            color: "white".into(),
            targets: vec![Target {
                id: "first".into(),
                name: "First".into(),
                variant: false,
                base: "first".into(),
                basis: None,
            }],
            through: PRIORITY_HORIZON,
            variant_witnesses: BTreeMap::new(),
            target_count: 1,
            rules: BTreeMap::new(),
        };
        let route_for_row = |index: u16| route((index & 1023) | ((index >> 10) << 12));
        let mut archive = Archive::default();
        for index in 0..8000 {
            let mut game = route_for_row(index);
            chess::visit_route(&game, |_, board, movement| {
                if board.turn() == Color::White {
                    let fen = chess::fen(board);
                    side.rules
                        .entry(chess::position_key(&fen).into())
                        .or_default()
                        .authored
                        .entry(chess::uci(movement))
                        .or_default()
                        .insert(0);
                }
                Ok(())
            })?;
            // All routes have the same eighteen-ply prefix length and game
            // replay checks the gap only when the learner actually moves.
            let terminal = chess::board_at(&game, game.moves.len())?;
            game.moves.push(chess::legal(&terminal).remove(0));
            archive.observe(
                &side,
                &crate::game_ir::Mainline::validate(&game)?,
                today(),
                &Default::default(),
                &|| false,
            )?;
        }
        let retained: usize = archive
            .evidence
            .gaps
            .values()
            .filter_map(|gap| gap.proof.as_ref().map(BTreeSet::len))
            .sum();
        assert_eq!(archive.evidence.gaps.len(), 8000);
        assert_eq!(
            retained,
            MAX_PROOF_POSITIONS / 18 * 18,
            "archive proof retained before projection"
        );

        let position = |route: &chess::Route| -> Result<_> {
            Ok(chess::position_id(&chess::board_at(
                route,
                route.moves.len(),
            )?))
        };
        let duplicate = route_for_row(0);
        let duplicate_position = position(&duplicate)?;
        let model_only = route_for_row(8000);
        let model_position = position(&model_only)?;
        let forecast = Forecast {
            totals: Totals {
                open: 1.,
                ..Totals::default()
            },
            gaps: vec![
                Predicted {
                    moves: model_only.moves,
                    probability: 0.75,
                },
                Predicted {
                    moves: duplicate.moves,
                    probability: 0.25,
                },
            ],
        };
        let (rows, _) = projection(
            vec![side],
            Some(BTreeMap::from([("white".into(), forecast)])),
            Some(archive),
            &|| false,
        )?;
        assert_eq!(rows.len(), 8001);
        assert_eq!(
            rows.iter()
                .filter_map(|row| row.proof.as_ref().map(BTreeSet::len))
                .sum::<usize>(),
            retained
        );
        let model_row = rows
            .iter()
            .find(|row| row.position == model_position)
            .unwrap();
        assert_eq!(model_row.maia, Some(0.75));
        assert_eq!(model_row.encounters, Some(0));
        assert!(model_row.proof.is_none());
        let shared = rows
            .iter()
            .find(|row| row.position == duplicate_position)
            .unwrap();
        assert_eq!(shared.maia, Some(0.25));
        assert_eq!(shared.encounters, Some(1));
        assert_eq!(shared.proof.as_ref().map(BTreeSet::len), Some(18));
        Ok(())
    }

    #[test]
    fn distinct_game_routes_join_at_transpositions_and_require_all_contributing_proof() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let db = crate::Database::init(&dir.path().join("transposes.sqlite"))?;
        save(&db, "Knight", "1. Nf3 d5 2. d4", "white", 0, None)?;
        save(&db, "Pawn", "1. d4 Nf6 2. Nf3", "white", 0, None)?;
        let side = capture(&db, &|| false)?.remove(0);
        let mut observed = Archive::default();
        for pgn in ["1. Nf3 d5 2. d4 Nf6 3. c4", "1. d4 Nf6 2. Nf3 d5 3. c4"] {
            let route = chess::parse_gap_pgn(pgn)?.main;
            observed.observe(
                &side,
                &crate::game_ir::Mainline::validate(&route)?,
                today(),
                &Default::default(),
                &|| false,
            )?;
        }
        let first = chess::parse_gap_pgn("1. Nf3 d5 2. d4 Nf6")?.main;
        let model: Forecast = serde_json::from_value(json!({
            "totals":{"covered":0.,"open":0.35,"outside":0.,"ended":0.,"unresolved":0.65},
            "gaps":[{"moves":first.moves,"probability":0.35}]
        }))?;
        let (rows, _) = projection(
            vec![side],
            Some(BTreeMap::from([("white".into(), model)])),
            Some(observed),
            &|| false,
        )?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].encounters, Some(2));
        assert_eq!(rows[0].games, Some(2));
        assert_eq!(rows[0].maia, Some(0.35));
        assert!(rows[0].forecast_incomplete);
        assert!(
            rows[0]
                .proof
                .as_ref()
                .unwrap()
                .contains(&chess::position_id(&chess::board_at(
                    &chess::parse_gap_pgn("1. d4 Nf6")?.main,
                    2
                )?))
        );
        Ok(())
    }
}
