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
mod tests;
