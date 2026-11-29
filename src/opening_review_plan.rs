//! Authored opening occurrences and Queue's bounded daily grouping policy.
use crate::chess;
use anyhow::Result;
use pgn_reader::shakmaty::Position;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

const TARGETS: usize = 6;
const PROMPTS: usize = 12;
const PLIES: usize = 24;
const ROUTES: usize = 32;
const PROJECTION_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug)]
pub struct Expired;
impl std::fmt::Display for Expired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Opening route preparation expired")
    }
}
impl std::error::Error for Expired {}

#[derive(Debug)]
struct Limit;
impl std::fmt::Display for Limit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Opening route projection reached its limit")
    }
}
impl std::error::Error for Limit {}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Step {
    pub ply: usize,
    pub card: String,
    pub fen: String,
    pub movement: String,
    pub opponent: Option<String>,
    pub availability: i64,
    pub schedule: i64,
    pub answers: Vec<String>,
    pub role: Role,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Scheduled,
    Recall,
    Rehearsal,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Segment {
    pub repertoire: String,
    pub line: String,
    pub color: String,
    pub start_at: usize,
    pub steps: Vec<Step>,
}

pub struct Route {
    pub repertoire: String,
    pub key: String,
    pub color: String,
    pub start_at: usize,
    pub route: chess::Route,
}

pub struct Reply {
    pub card: String,
    pub answers: Vec<String>,
    pub availability: i64,
    pub schedule: i64,
    pub introduced: bool,
    pub committed: bool,
    pub blocks_setup: bool,
}

pub type Replies = HashMap<(String, String), Reply>;

pub fn compile(
    routes: &[Route],
    replies: &Replies,
    expired: impl Fn() -> bool,
) -> Result<Vec<Segment>> {
    let mut segments = Vec::new();
    let mut bytes = 0;
    for route in routes {
        anyhow::ensure!(!expired(), Expired);
        let mut steps = Vec::new();
        let mut supported = Vec::new();
        let walked = chess::visit_route(&route.route, |ply, board, movement| {
            anyhow::ensure!(!expired(), Expired);
            anyhow::ensure!(bytes < PROJECTION_BYTES, Limit);
            let canonical = chess::uci(movement);
            if chess::color_name(board.turn()) == route.color {
                let key = (route.repertoire.clone(), chess::position_id(board));
                if let Some(reply) = replies.get(&key).filter(|reply| {
                    ply >= route.start_at
                        && reply.introduced
                        && !reply.blocks_setup
                        && reply.answers.contains(&canonical)
                }) {
                    let fen = chess::fen(board);
                    bytes += std::mem::size_of::<Step>()
                        + fen.len()
                        + reply.card.len()
                        + reply
                            .answers
                            .iter()
                            .map(|answer| answer.len() + std::mem::size_of::<String>())
                            .sum::<usize>()
                        + 2 * canonical.len();
                    steps.push(Step {
                        ply,
                        card: reply.card.clone(),
                        fen,
                        movement: canonical,
                        opponent: None,
                        availability: reply.availability,
                        schedule: reply.schedule,
                        answers: reply.answers.clone(),
                        role: if reply.committed {
                            Role::Rehearsal
                        } else {
                            Role::Recall
                        },
                    });
                } else {
                    add_segment(&mut supported, route, &mut steps);
                }
            } else if let Some(previous) = steps.last_mut() {
                previous.opponent = Some(canonical);
            }
            Ok(())
        });
        match walked {
            Ok(()) => {
                add_segment(&mut supported, route, &mut steps);
                segments.extend(supported);
            }
            Err(error) if error.is::<Expired>() => return Err(error),
            Err(error) if error.is::<Limit>() => break,
            // An unusable source route contributes no membership. Independent
            // legal routes and direct-position due work remain available.
            Err(_) => continue,
        }
    }
    Ok(segments)
}

fn add_segment(segments: &mut Vec<Segment>, route: &Route, steps: &mut Vec<Step>) {
    if !steps.is_empty() {
        segments.push(Segment {
            repertoire: route.repertoire.clone(),
            line: route.key.clone(),
            color: route.color.clone(),
            start_at: route.start_at,
            steps: std::mem::take(steps),
        });
    }
}

/// Cursor over one frozen due order and its candidate index. The caller
/// supplies routes in canonical order and may pause between complete units.
#[derive(Default)]
pub struct Grouping {
    routes: Vec<Segment>,
    index: HashMap<String, Vec<(usize, usize)>>,
    due: Vec<String>,
    pending: HashSet<String>,
    singleton: HashSet<String>,
    assigned: HashSet<String>,
    exposure: HashSet<String>,
    cursor: usize,
    segments: Vec<(String, Segment)>,
}

impl Grouping {
    pub fn new(due: Vec<String>, singleton: HashSet<String>) -> Self {
        let pending = due.iter().cloned().collect();
        Self {
            due,
            singleton,
            pending,
            ..Self::default()
        }
    }

    pub fn add(&mut self, route: Segment) {
        for (at, step) in route.steps.iter().enumerate() {
            if self.pending.contains(&step.card) {
                let candidates = self.index.entry(step.card.clone()).or_default();
                if candidates.len() < ROUTES {
                    candidates.push((self.routes.len(), at));
                }
            }
        }
        self.routes.push(route);
    }

    pub fn advance(&mut self, expired: &impl Fn() -> bool) -> bool {
        while let Some(anchor) = self.due.get(self.cursor) {
            if expired() {
                return false;
            }
            self.cursor += 1;
            if self.assigned.contains(anchor) {
                continue;
            }
            let candidates = self.index.get(anchor).into_iter().flatten();
            let best = candidates
                .filter_map(|&(route, at)| {
                    (!self.singleton.contains(anchor))
                        .then(|| {
                            candidate(
                                &self.routes[route],
                                at,
                                &self.pending,
                                &self.assigned,
                                &self.singleton,
                            )
                        })
                        .flatten()
                })
                .min_by(|(a, n), (b, m)| {
                    let score = |s: &Segment, targets: usize| {
                        (
                            std::cmp::Reverse(targets),
                            s.steps.len() - targets,
                            s.steps.last().unwrap().ply - s.steps[0].ply,
                        )
                    };
                    score(a, *n).cmp(&score(b, *m)).then_with(|| {
                        (&a.repertoire, &a.line, a.steps[0].ply).cmp(&(
                            &b.repertoire,
                            &b.line,
                            b.steps[0].ply,
                        ))
                    })
                });
            if let Some((mut segment, _)) = best {
                for step in &mut segment.steps {
                    if step.role == Role::Scheduled {
                        self.assigned.insert(step.card.clone());
                    } else if self.exposure.contains(&step.card) {
                        step.role = Role::Rehearsal;
                    }
                    self.exposure.insert(step.card.clone());
                }
                self.segments.push((anchor.clone(), segment));
            } else {
                self.assigned.insert(anchor.clone());
                self.exposure.insert(anchor.clone());
            }
        }
        true
    }

    pub fn finish(self) -> Vec<(String, Segment)> {
        self.segments
    }
}

#[cfg(test)]
fn group(
    routes: &[Segment],
    due: &[&str],
    singleton: &HashSet<String>,
    expired: impl Fn() -> bool,
) -> Result<Vec<(String, Segment)>> {
    let mut ordered: Vec<_> = routes.iter().collect();
    ordered.sort_unstable_by_key(|r| (&r.repertoire, &r.line, r.steps[0].ply));
    let mut build = Grouping::new(
        due.iter().map(|id| (*id).to_owned()).collect(),
        singleton.clone(),
    );
    for route in ordered {
        anyhow::ensure!(!expired(), Expired);
        build.add(route.clone());
    }
    anyhow::ensure!(build.advance(&expired), Expired);
    Ok(build.finish())
}

fn candidate(
    route: &Segment,
    anchor: usize,
    pending: &HashSet<String>,
    assigned: &HashSet<String>,
    singleton: &HashSet<String>,
) -> Option<(Segment, usize)> {
    let mut start = anchor.saturating_sub(PROMPTS - 1);
    while route.steps[anchor].ply - route.steps[start].ply >= PLIES {
        start += 1;
    }
    if let Some(boundary) = route.steps[start..=anchor]
        .iter()
        .rposition(|step| pending.contains(step.card.as_str()) && singleton.contains(&step.card))
    {
        start += boundary + 1;
    }
    while route
        .steps
        .get(start..=anchor)?
        .iter()
        .map(|step| step.card.as_str())
        .filter(|card| pending.contains(*card) && !assigned.contains(*card))
        .collect::<HashSet<_>>()
        .len()
        > TARGETS
    {
        start += 1;
    }
    let mut targets = HashSet::new();
    let mut end = None;
    let mut steps = Vec::new();
    for step in route.steps.iter().skip(start).take(PROMPTS) {
        if step.ply - route.steps[start].ply >= PLIES {
            break;
        }
        let mut step = step.clone();
        let card = step.card.as_str();
        if pending.contains(card) && !assigned.contains(card) && !targets.contains(&step.card) {
            if singleton.contains(card) || targets.len() == TARGETS {
                break;
            }
            targets.insert(step.card.clone());
            step.role = Role::Scheduled;
            end = Some(steps.len() + 1);
        } else if assigned.contains(card) || targets.contains(&step.card) {
            step.role = Role::Rehearsal;
        }
        steps.push(step);
    }
    if !targets.contains(&route.steps[anchor].card) {
        return None;
    }
    steps.truncate(end?);
    steps.last_mut()?.opponent = None;
    Some((
        Segment {
            repertoire: route.repertoire.clone(),
            line: route.line.clone(),
            color: route.color.clone(),
            start_at: route.start_at,
            steps,
        },
        targets.len(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(
        repertoire: &str,
        key: &str,
        fen: &str,
        color: &str,
        start_at: usize,
        moves: &[&str],
    ) -> Route {
        Route {
            repertoire: repertoire.into(),
            key: key.into(),
            color: color.into(),
            start_at,
            route: chess::Route {
                fen: fen.into(),
                moves: moves.iter().map(|m| m.to_string()).collect(),
            },
        }
    }

    fn replies(routes: &[Route]) -> Result<Replies> {
        let mut out = Replies::new();
        for route in routes {
            chess::visit_route(&route.route, |_, board, movement| {
                if chess::color_name(board.turn()) == route.color {
                    let position = chess::position_id(board);
                    let card = chess::id(&[&route.repertoire, &position, &chess::uci(movement)]);
                    out.entry((route.repertoire.clone(), position))
                        .or_insert(Reply {
                            card,
                            answers: vec![chess::uci(movement)],
                            availability: 1,
                            schedule: 1,
                            introduced: true,
                            committed: false,
                            blocks_setup: false,
                        });
                }
                Ok(())
            })?;
        }
        Ok(out)
    }

    #[test]
    fn authored_scope_retains_black_castling_en_passant_and_promotion() -> Result<()> {
        let routes = [
            fixture(
                "black",
                "arbitrary",
                "4k2r/8/8/8/8/8/8/R3K3 b Qk - 0 1",
                "black",
                2,
                &["e8g8", "e1c1", "f8b8"],
            ),
            fixture(
                "black",
                "castle",
                "4k2r/8/8/8/8/8/8/R3K3 b Qk - 0 1",
                "black",
                0,
                &["e8g8"],
            ),
            fixture(
                "promotion",
                "promotion",
                "4k3/P7/8/8/8/8/8/4K3 w - - 0 1",
                "white",
                0,
                &["a7a8q"],
            ),
            fixture(
                "ep",
                "ep",
                "4k3/8/8/3pP3/8/8/8/4K3 w - d6 0 1",
                "white",
                0,
                &["e5d6"],
            ),
        ];
        let segments = compile(&routes, &replies(&routes)?, || false)?;
        assert_eq!(segments.len(), 4);
        assert_eq!(segments[0].steps[0].ply, 2);
        assert_eq!(segments[0].steps[0].movement, "f8b8");
        assert_eq!(
            segments[0].steps[0].fen,
            chess::fen(&chess::board_at(&routes[0].route, 2)?)
        );
        let identities = segments
            .iter()
            .map(|r| r.steps[0].movement.as_str())
            .collect::<Vec<_>>();
        assert_eq!(identities, ["f8b8", "e8g8", "a7a8q", "e5d6"]);
        Ok(())
    }

    #[test]
    fn branch_transposition_and_shared_prefix_assign_once_in_any_capture_order() -> Result<()> {
        let routes = [
            fixture(
                "white",
                "first",
                "",
                "white",
                0,
                &["d2d4", "d7d5", "g1f3", "g8f6", "c2c4"],
            ),
            fixture(
                "white",
                "second",
                "",
                "white",
                0,
                &["d2d4", "g8f6", "g1f3", "d7d5", "c2c4"],
            ),
        ];
        let mut segments = compile(&routes, &replies(&routes)?, || false)?;
        let first = &segments[0].steps;
        let second = &segments[1].steps;
        assert_eq!(first[0].card, second[0].card);
        assert_eq!(first[2].card, second[2].card);
        assert_ne!(first[1].card, second[1].card);
        let due = [
            first[0].card.clone(),
            first[1].card.clone(),
            second[1].card.clone(),
            first[2].card.clone(),
        ];
        let due = due.iter().map(String::as_str).collect::<Vec<_>>();
        let make = |segments: &[Segment]| group(segments, &due, &HashSet::new(), || false);
        let grouped = make(&segments)?;
        assert_eq!(grouped[0].1.line, "first");
        assert_eq!(grouped[1].1.line, "second");
        assert_eq!(grouped[1].1.steps[0].role, Role::Rehearsal);
        assert_eq!(grouped[1].1.steps.len(), 2);
        assert_eq!(
            grouped
                .iter()
                .flat_map(|(_, segment)| &segment.steps)
                .filter(|step| step.role == Role::Scheduled)
                .count(),
            due.len()
        );
        segments.reverse();
        assert_eq!(
            serde_json::to_value(make(&segments)?)?,
            serde_json::to_value(grouped)?
        );
        Ok(())
    }

    #[test]
    fn expired_planning_cannot_return_an_authoritative_partial_draft() -> Result<()> {
        let routes = [fixture(
            "white",
            "long",
            "",
            "white",
            0,
            &["e2e4", "e7e5", "g1f3", "b8c6", "f1b5"],
        )];
        let facts = replies(&routes)?;
        let expired_compile = compile(&routes, &facts, || true).unwrap_err();
        assert!(expired_compile.is::<Expired>());
        let full = compile(&routes, &facts, || false)?;
        let due = full[0]
            .steps
            .iter()
            .map(|step| step.card.as_str())
            .collect::<Vec<_>>();
        let checks = std::cell::Cell::new(0);
        let expired = || {
            checks.set(checks.get() + 1);
            checks.get() > 2
        };
        assert!(
            group(&full, &due, &HashSet::new(), expired)
                .unwrap_err()
                .is::<Expired>()
        );
        assert_eq!(group(&full, &due, &HashSet::new(), || false)?.len(), 1);
        Ok(())
    }

    #[test]
    fn caps_keep_the_anchor_and_missing_bridges_split_the_route() -> Result<()> {
        let route = fixture(
            "white",
            "long",
            "",
            "white",
            0,
            &[
                "a2a3", "a7a6", "b2b3", "b7b6", "c2c3", "c7c6", "d2d3", "d7d6", "e2e3", "e7e6",
                "f2f3", "f7f6", "g2g3", "g7g6", "h2h3", "h7h6", "a3a4", "a6a5", "b3b4", "b6b5",
                "c3c4", "c6c5", "d3d4", "d6d5", "e3e4", "e6e5", "f3f4",
            ],
        );
        let mut facts = replies(std::slice::from_ref(&route))?;
        let segments = compile(std::slice::from_ref(&route), &facts, || false)?;
        let due = segments[0]
            .steps
            .iter()
            .map(|s| s.card.as_str())
            .rev()
            .collect::<Vec<_>>();
        let planned = group(&segments, &due, &HashSet::new(), || false)?;
        assert_eq!(&planned[0].0, due[0]);
        assert!(planned.iter().all(|(_, segment)| {
            segment.steps.len() <= PROMPTS
                && segment
                    .steps
                    .iter()
                    .filter(|s| s.role == Role::Scheduled)
                    .count()
                    <= TARGETS
                && segment.steps.last().unwrap().ply - segment.steps[0].ply < PLIES
        }));
        let middle = &segments[0].steps[3].card;
        facts
            .values_mut()
            .find(|reply| &reply.card == middle)
            .unwrap()
            .introduced = false;
        let split = compile(&[route], &facts, || false)?;
        assert_eq!(split.len(), 2);
        assert!(
            split
                .iter()
                .all(|segment| segment.steps.iter().all(|s| &s.card != middle))
        );
        Ok(())
    }
}
