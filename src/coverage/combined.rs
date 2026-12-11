//! Combined opening coverage for each side. Inputs are immutable, published
//! authored replies and explicit coverage marks. Each game or model path
//! stops at its first outcome.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, ensure};
use pgn_reader::shakmaty::{Chess, Color, Position};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    exclusion,
    priority::{self, RankedGap},
};
use crate::{catalog, chess, games, opening_variants, optional_read};

const MAX_TARGETS: usize = 128;
const MAX_FACTS: usize = 100_000;
const MAX_GAMES: u64 = 32_768;
pub(super) const STARTING_FEN: &str = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";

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
            through: priority::HORIZON,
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
    chess::visit_route(route, |_, board, movement| {
        ensure!(!stopped(), optional_read::Unavailable);
        let position = chess::position_id(board);
        let played = chess::uci(movement);
        marked.extend(exclusion::edge_targets(db, color, &position, &played)?);
        ensure!(!marked.contains(""), catalog::Stale);
        if chess::color_name(board.turn()) == color {
            probes.push(DecisionProbe {
                position,
                played: Some(played),
                marked: marked.clone(),
                covered: false,
            });
        }
        Ok(())
    })?;
    probes.push(DecisionProbe {
        position: position.into(),
        played: None,
        marked,
        covered: false,
    });

    let mut after = String::new();
    let mut scopes = 0;
    let mut roster = Vec::new();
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
            }
            probe.observe(db, color, &base, reply_move.as_deref(), reply.quarantined)?;
        }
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
            if still_live
                && opening_variants::basis(db, &witness.base, color, &witness.variant)?
                    == witness.basis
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
                if let Some((target, basis)) = last
                    .iter()
                    .filter_map(|owner| self.targets.get(*owner))
                    .find_map(|target| target.basis.as_ref().map(|basis| (target, basis)))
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
    deviated: u64,
    total: u64,
}

#[derive(Default)]
pub(super) struct Archive {
    totals: BTreeMap<String, Observed>,
    gaps: BTreeMap<(String, String), Evidence>,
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
                && chess::within_learner_horizon(&board, board.turn(), priority::HORIZON)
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
    route: Option<chess::Route>,
    proof: Option<BTreeSet<String>>,
}

fn contributes(
    gaps: &mut BTreeMap<(String, String), Evidence>,
    color: &str,
    position: String,
    moves: Vec<String>,
    probability: Option<f64>,
    proof: Vec<String>,
) -> Result<()> {
    ensure!(
        gaps.len() < priority::MAX_ROWS || gaps.contains_key(&(color.into(), position.clone())),
        optional_read::Unavailable
    );
    let gap = gaps
        .entry((color.into(), position))
        .or_insert_with(|| Evidence {
            proof: Some(BTreeSet::new()),
            ..Default::default()
        });
    if let Some(probability) = probability {
        ensure!(
            probability.is_finite() && (0. ..=1.).contains(&probability),
            optional_read::Unavailable
        );
        *gap.maia.get_or_insert(0.) += probability;
    } else {
        gap.games += 1;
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
    priority::extend_proof(&mut gap.proof, proof);
    Ok(())
}

impl Archive {
    fn observe(&mut self, side: &Side, game: &crate::game_ir::Mainline) -> Result<()> {
        if game.start() != STARTING_FEN {
            return Ok(());
        }
        let count = self.totals.entry(side.color.clone()).or_default();
        ensure!(count.total < MAX_GAMES, optional_read::Unavailable);
        count.total += 1;
        let learner = if side.color == "white" {
            Color::White
        } else {
            Color::Black
        };
        let mut board = Chess::default();
        let mut active: Contributors = (0..side.target_count).collect();
        let mut route = Vec::new();
        let mut proof = Vec::new();
        for movement in game.moves().take(20) {
            let fen = chess::fen(&board);
            let position = chess::position_id(&board);
            let rule = side.rules.get(chess::position_key(&fen));
            let marked = rule.and_then(|rule| rule.excluded.get(&movement));
            if marked.is_some_and(|marked| marked.cuts(&active)) {
                count.totals.outside += 1;
                return Ok(());
            }
            if board.turn() == learner {
                if rule.is_none_or(|rule| {
                    !rule
                        .authored
                        .keys()
                        .any(|reply| rule.live_reply(reply, &active))
                }) {
                    if rule.is_some_and(|rule| !rule.held.is_disjoint(&active)) {
                        count.totals.unresolved += 1;
                    } else {
                        count.totals.open += 1;
                        contributes(&mut self.gaps, &side.color, position, route, None, proof)?;
                    }
                    return Ok(());
                }
                if !rule.is_some_and(|rule| rule.live_reply(&movement, &active)) {
                    count.deviated += 1;
                    return Ok(());
                }
                if board.fullmoves().get() == side.through {
                    count.totals.covered += 1;
                    return Ok(());
                }
            }
            if let Some(marked) = marked {
                active.retain(|target| !marked.targets.contains(target));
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
    stopped: &dyn Fn() -> bool,
    still_current: impl Fn(&Connection) -> Result<bool>,
) -> Result<Archive> {
    let day_date = chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d")?;
    let floor = (day_date - chrono::Days::new(29)).to_string();
    let mut archive = Archive::default();
    let mut window = games::CoverageWindow::recent(day_date, through);
    for _ in 0..8192 {
        ensure!(!stopped(), optional_read::Unavailable);
        let tx = db.transaction()?;
        ensure!(still_current(&tx)?, catalog::Stale);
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
            archive.observe(side, &game)?;
        }
    }
    Err(optional_read::Unavailable.into())
}

pub(super) fn projection(
    sides: Vec<Side>,
    mut model: Option<BTreeMap<String, Forecast>>,
    mut archive: Option<Archive>,
    stopped: &dyn Fn() -> bool,
) -> Result<(Vec<RankedGap>, Vec<Value>)> {
    ensure!(
        model.is_some()
            || archive
                .as_ref()
                .is_some_and(|archive| !archive.totals.is_empty()),
        optional_read::Unavailable
    );
    let mut gaps = archive
        .as_mut()
        .map(|archive| std::mem::take(&mut archive.gaps))
        .unwrap_or_default();
    let mut ranked = Vec::new();
    let mut summary = Vec::new();
    let mut proof_budget = 131_072usize;
    for side in sides {
        let forecast = model.as_mut().and_then(|m| m.remove(&side.color));
        let forecast = forecast.as_ref();
        if let Some(forecast) = forecast {
            ensure!(forecast.gaps.len() <= 3000, optional_read::Unavailable);
            for gap in &forecast.gaps {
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
                contributes(
                    &mut gaps,
                    &side.color,
                    chess::position_id(&board),
                    gap.moves.clone(),
                    Some(gap.probability),
                    proof,
                )?;
            }
        }
        let observed = archive
            .as_mut()
            .map(|a| a.totals.remove(&side.color).unwrap_or_default());
        summary.push(
            json!({"color":side.color,"maia":forecast.map(|forecast| &forecast.totals),
            "games":observed,"targets":side.targets}),
        );
        for ((_, position), gap) in gaps.extract_if(.., |(color, _), _| color == &side.color) {
            ensure!(!stopped(), optional_read::Unavailable);
            let route = gap.route.expect("a contributing gap has a route");
            let games = observed.as_ref().map(|observed| observed.total);
            let count = games.map(|_| gap.games);
            let maia = gap.maia.map(|mass| mass.min(1.)).or_else(|| {
                forecast
                    .filter(|forecast| forecast.totals.unresolved < 1e-8)
                    .map(|_| 0.)
            });
            let proof = gap.proof.filter(|proof| {
                if let Some(remaining) = proof_budget.checked_sub(proof.len()) {
                    proof_budget = remaining;
                    true
                } else {
                    false
                }
            });
            let (destinations, destination, witnesses) = side.destinations(&route)?;
            let mut row =
                RankedGap::combined(position, side.color.clone(), maia, count, games, proof)
                    .with_route(route, destinations, destination);
            row.variant_witnesses = witnesses;
            row.provisional |= forecast.is_some_and(|forecast| forecast.totals.unresolved > 1e-8);
            ranked.push(row);
        }
    }
    ranked.sort_by(priority::compare_rows);
    Ok((ranked, summary))
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let mut db = crate::Database::init(&dir.path().join("union.sqlite"))?;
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
        let observed = archive(
            &mut db,
            std::slice::from_ref(&side),
            "2026-12-10",
            through,
            &|| false,
            |_| Ok(true),
        )?;
        let (rows, summary) = projection(vec![side], None, Some(observed), &|| false)?;
        assert_eq!(rows.len(), 1);
        let expected = chess::parse_gap_pgn("1. e4 c5 2. Nc3")?.main;
        assert_eq!(
            rows[0].position,
            chess::position_id(&chess::board_at(&expected, 3)?)
        );
        assert_eq!(rows[0].encounters, Some(2));
        assert_eq!(rows[0].reached_anchor, Some(4));
        assert_eq!(
            summary[0]["games"],
            json!({"covered":0,"open":2,"outside":0,"ended":1,"unresolved":0,"deviated":1,"total":4})
        );

        let d4 = chess::parse_gap_pgn("1. d4")?.main;
        let side = black(&db)?;
        let mut observed = Archive::default();
        let played = chess::parse_gap_pgn("1. d4 d5")?.main;
        observed.observe(&side, &crate::game_ir::Mainline::validate(&played)?)?;
        assert_eq!(
            observed.gaps.len(),
            1,
            "a lead-in is not an authored learner reply"
        );
        assert_eq!(
            observed.gaps.keys().next().unwrap().1,
            chess::position_id(&chess::board_at(&d4, 1)?)
        );
        assert!(side.targets.iter().any(|target| target.id == slav));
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
        totals.observe(&black(&db)?, &played)?;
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
        totals.observe(&black(&db)?, &played)?;
        assert_eq!(
            totals.totals["black"].totals.open, 1,
            "a marked scope may no longer furnish its reply"
        );
        set("")?;
        let mut totals = Archive::default();
        totals.observe(&black(&db)?, &played)?;
        assert_eq!(totals.totals["black"].totals.outside, 1);
        assert!(totals.gaps.is_empty());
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
            observed.observe(&side, &crate::game_ir::Mainline::validate(&route)?)?;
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
        assert_eq!(rows[0].reached_anchor, Some(2));
        assert!((rows[0].score - (2. + 20. * 0.35) / 22.).abs() < 1e-8);
        Ok(())
    }
}
