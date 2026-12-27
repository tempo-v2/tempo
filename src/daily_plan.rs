//! Queue policy for selecting and mixing eligible daily work.

use std::{
    collections::HashSet,
    future::Future,
    pin::pin,
    task::{Context, Poll, Waker},
};

pub(crate) fn complete_inline<T>(work: impl Future<Output = T>) -> T {
    match pin!(work).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(output) => output,
        Poll::Pending => unreachable!("inline planning has no suspension points"),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Review,
    Introduction,
}

impl Group {
    pub fn other(self) -> Self {
        match self {
            Self::Review => Self::Introduction,
            Self::Introduction => Self::Review,
        }
    }
}

const MIX_UNIT: i64 = 1_000_000;

/// Return the preferred group and the balance to save if its head is taken.
pub fn mix(day: &str, balance: i64, reviews: i64, introductions: i64) -> (Group, i64) {
    if introductions == 0 {
        return (Group::Review, 0);
    }
    if reviews == 0 {
        return (Group::Introduction, 0);
    }

    // Use a different threshold for each remaining introduction count. Keep
    // the variation small enough to spread introductions between reviews.
    let mut hash = blake3::Hasher::new();
    hash.update(day.as_bytes());
    hash.update(&introductions.to_le_bytes());
    let bytes = hash.finalize();
    let sample = u32::from_le_bytes(bytes.as_bytes()[..4].try_into().unwrap());
    let threshold = 350_000 + i64::from(sample % 300_001);
    let next = review_balance(balance, reviews, introductions);
    if next >= threshold {
        (Group::Introduction, next - MIX_UNIT)
    } else {
        (Group::Review, next)
    }
}

/// Accrue the share for an actual review without spending introduction credit.
pub fn review_balance(balance: i64, reviews: i64, introductions: i64) -> i64 {
    if reviews == 0 || introductions == 0 {
        return balance;
    }
    let total = reviews + introductions;
    balance + (MIX_UNIT * introductions + total / 2) / total
}

/// A member moved into an opening pass spends credit only for an introduction.
pub(super) fn opening_pass_balance(balance: i64, reviews: i64, introductions: i64, new: bool) -> i64 {
    if reviews == 0 || introductions == 0 {
        return 0;
    }
    review_balance(balance, reviews, introductions) - i64::from(new) * MIX_UNIT
}

/// Openings supplies alternative prerequisite routes. A standalone exercise has
/// no prerequisite, and unresolved content evidence cannot authorize admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prerequisites {
    NoneRequired,
    Routes(Vec<Vec<String>>),
    Unknown,
}

/// Rank only ordinary introductions. Keep the supplied base order intact on
/// ties, including all unseen cards. Yield throughout large preparations.
pub(crate) async fn encounter_order<'a>(
    base: &'a [String],
    scores: &std::collections::HashMap<String, f64>,
    stopped: &impl AsyncFn() -> bool,
) -> Option<std::borrow::Cow<'a, [String]>> {
    if scores.is_empty() {
        return Some(std::borrow::Cow::Borrowed(base));
    }
    let mut ranked = std::collections::BTreeSet::new();
    for (ordinal, card) in base.iter().enumerate() {
        if stopped().await {
            return None;
        }
        // Positive finite IEEE-754 values have monotone unsigned encodings.
        let score = scores.get(card).copied().filter(|s| s.is_finite() && *s > 0.).unwrap_or(0.);
        ranked.insert((std::cmp::Reverse(score.to_bits()), ordinal));
    }
    let mut order = Vec::with_capacity(base.len());
    for (_, ordinal) in ranked {
        if stopped().await {
            return None;
        }
        order.push(base[ordinal].clone());
    }
    Some(std::borrow::Cow::Owned(order))
}

pub struct Candidate {
    pub card: String,
    pub prerequisites: Prerequisites,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selection {
    pub card: String,
    /// Selected or pinned parents whose durable introductions still need to be
    /// accepted before this card can be issued.
    pub waiting_on: Vec<String>,
}

/// Pick the highest ordered feasible candidate repeatedly. All non-introduced
/// parents in the chosen route must already have a slot in this day's plan.
pub fn pick(
    ordered: &[Candidate],
    introduced: &HashSet<String>,
    pinned: &HashSet<String>,
    limit: usize,
) -> Vec<Selection> {
    pick_until(ordered, introduced, pinned, limit, || false).expect("unbounded planning")
}

pub fn pick_until(
    ordered: &[Candidate],
    introduced: &HashSet<String>,
    pinned: &HashSet<String>,
    limit: usize,
    expired: impl Fn() -> bool,
) -> Option<Vec<Selection>> {
    complete_inline(pick_resumable(ordered, introduced, pinned, limit, async || expired()))
}

pub(crate) async fn pick_resumable(
    ordered: &[Candidate],
    introduced: &HashSet<String>,
    pinned: &HashSet<String>,
    limit: usize,
    expired: impl AsyncFn() -> bool,
) -> Option<Vec<Selection>> {
    let mut no_prerequisites = pinned.is_empty() && introduced.is_empty();
    if no_prerequisites {
        for candidate in ordered {
            if expired().await {
                return None;
            }
            if candidate.prerequisites != Prerequisites::NoneRequired {
                no_prerequisites = false;
                break;
            }
        }
    }
    if no_prerequisites {
        let mut seen = HashSet::new();
        let mut selected = Vec::new();
        for candidate in ordered {
            if expired().await {
                return None;
            }
            if selected.len() == limit {
                return Some(selected);
            }
            if seen.insert(&candidate.card) {
                selected.push(Selection {
                    card: candidate.card.clone(),
                    waiting_on: Vec::new(),
                });
            }
        }
        return (!expired().await).then_some(selected);
    }
    let mut allocated: HashSet<&str> = pinned.iter().map(String::as_str).collect();
    let mut selected = Vec::new();
    while selected.len() < limit {
        let mut next = None;
        for candidate in ordered {
            if expired().await {
                return None;
            }
            if introduced.contains(&candidate.card) || allocated.contains(candidate.card.as_str()) {
                continue;
            }
            let waiting_on = match &candidate.prerequisites {
                Prerequisites::NoneRequired => Vec::new(),
                Prerequisites::Routes(routes) => {
                    let mut best: Option<Vec<&String>> = None;
                    for route in routes {
                        if expired().await {
                            return None;
                        }
                        let waiting = route
                            .iter()
                            .filter(|parent| !introduced.contains(*parent))
                            .map(|parent| allocated.contains(parent.as_str()).then_some(parent))
                            .collect::<Option<Vec<_>>>();
                        if let Some(waiting) = waiting
                            && best
                                .as_ref()
                                .is_none_or(|old| (waiting.len(), &waiting) < (old.len(), old))
                        {
                            best = Some(waiting);
                        }
                    }
                    let Some(best) = best else { continue };
                    best.into_iter().cloned().collect()
                }
                Prerequisites::Unknown => continue,
            };
            next = Some((candidate.card.as_str(), waiting_on));
            break;
        }
        let Some((card, waiting_on)) = next else {
            break;
        };
        allocated.insert(card);
        selected.push(Selection {
            card: card.to_owned(),
            waiting_on,
        });
    }
    Some(selected)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(id: &str, parents: &[&[&str]]) -> Candidate {
        Candidate {
            card: id.to_owned(),
            prerequisites: if parents.is_empty() {
                Prerequisites::NoneRequired
            } else {
                Prerequisites::Routes(
                    parents
                        .iter()
                        .map(|route| route.iter().map(|parent| (*parent).to_owned()).collect())
                        .collect(),
                )
            },
        }
    }

    #[test]
    fn new_parents_count_against_the_cap_and_are_issued_first() {
        let ordered = [
            card("descendant", &[&["parent"]]),
            card("parent", &[]),
            card("standalone", &[]),
        ];
        let introduced = HashSet::new();
        let pinned = HashSet::new();
        assert_eq!(
            pick(&ordered, &introduced, &pinned, 2),
            [
                Selection {
                    card: "parent".to_owned(),
                    waiting_on: vec![],
                },
                Selection {
                    card: "descendant".to_owned(),
                    waiting_on: vec!["parent".to_owned()],
                },
            ]
        );
        assert_eq!(pick(&ordered, &introduced, &pinned, 1).len(), 1);
    }

    #[test]
    fn alternate_introduced_route_is_ready_and_unresolved_never_enters() {
        let ordered = [
            Candidate {
                card: "unresolved".into(),
                prerequisites: Prerequisites::Unknown,
            },
            card("target", &[&["pinned"], &["known"], &["absent"]]),
            card("pinned", &[]),
        ];
        let introduced = HashSet::from(["known".to_owned()]);
        let pinned = HashSet::from(["pinned".to_owned()]);
        assert_eq!(
            pick(&ordered, &introduced, &pinned, 2),
            [Selection {
                card: "target".to_owned(),
                waiting_on: vec![],
            }]
        );
        assert_eq!(
            pick(&ordered, &HashSet::new(), &pinned, 2)[0].waiting_on,
            ["pinned"]
        );
    }
}
