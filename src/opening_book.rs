//! First-departure evidence over all live authored lines, independent of Games reports.
use crate::{catalog::MissTarget, chess, game_ir::Mainline, opening_catalog::MissRoute};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::{Chess, Color, Position};
use rusqlite::Connection;
use std::collections::{HashMap, HashSet};

/// The retained Catalog revision paired with the published replies and routes
/// in `Book::capture`. Queue projection changes do not advance it.
pub fn revision(db: &Connection) -> Result<i64> {
    Ok(db.query_row("SELECT authoring FROM daily_clock", [], |r| r.get(0))?)
}

/// Game verification includes linked branches. Both publication clocks only
/// advance. Their sum therefore changes on either edit. Keep linked epochs
/// distinct from all legacy base-only receipts and the -1 refresh sentinel.
pub(crate) fn game_revision(db: &Connection) -> Result<i64> {
    let base = revision(db)?;
    let variants = crate::opening_variants::coverage_revision(db)?;
    if variants == 0 {
        return Ok(base);
    }
    (-2i64).checked_sub(base).and_then(|v| v.checked_sub(variants))
        .ok_or_else(|| anyhow::anyhow!("Opening game revision exhausted"))
}

const CAPTURE_LIMIT: usize = 32 * 1024 * 1024;

#[derive(Default)]
pub struct Cache(Option<(i64, Book)>);

impl Cache {
    pub fn current<'a>(
        &'a mut self,
        db: &Connection,
        revision: i64,
        stopping: &dyn Fn() -> bool,
    ) -> Result<&'a Book> {
        if self.0.as_ref().is_none_or(|(saved, _)| *saved != revision) {
            self.0 = Some((revision, Book::capture(db, stopping)?));
        }
        Ok(&self.0.as_ref().expect("captured opening book").1)
    }
}

type Key = (String, String);

#[derive(Default)]
pub struct Book {
    roots: HashMap<Key, usize>,
    nodes: Vec<HashMap<String, Edge>>,
    setup: HashMap<usize, HashSet<String>>,
}

pub(crate) enum CoverageDeparture<'a> {
    LearnerMiss,
    Opponent {
        ply: usize,
        setup: HashMap<usize, &'a HashSet<String>>,
    },
}

fn sole_owner(edges: &HashMap<String, Edge>) -> Option<&Owner> {
    (edges.len() == 1).then(|| &edges.values().next().expect("singleton reply").owner)
}

struct Edge {
    next: usize,
    owner: Owner,
}

#[derive(Default)]
enum Owner {
    #[default]
    Unavailable,
    Card(Box<MissTarget>, String, Option<MissRoute>),
    Ambiguous,
}

impl Owner {
    fn observe(&mut self, target: &MissTarget, line: &str, witness: Option<MissRoute>) {
        match self {
            Self::Unavailable => *self = Self::Card(Box::new(target.clone()), line.to_owned(), witness),
            Self::Card(prior, _, _) if prior.card_id != target.card_id => *self = Self::Ambiguous,
            _ => {}
        }
    }
}

pub enum Decision {
    Miss {
        ply: usize,
        played: String,
        target: Box<MissTarget>,
        route: MissRoute,
    },
    NoMiss {
        matched_plies: usize,
        reason: &'static str,
        ply: Option<usize>,
    },
}

/// Effective linked choices constrain comparisons but never supply a new
/// learning target. Preserve distinct replies even across move orders.
#[derive(Default)]
pub(crate) struct LinkedReplies(HashMap<String, Option<String>>);

impl LinkedReplies {
    pub(crate) fn agrees(&self, position: &str, answer: &str) -> bool {
        self.0.get(position).is_none_or(|reply| reply.as_deref() == Some(answer))
    }
}

impl Book {
    fn new_node(&mut self) -> usize {
        let id = self.nodes.len();
        self.nodes.push(HashMap::new());
        id
    }

    fn capture(db: &Connection, stopping: &dyn Fn() -> bool) -> Result<Self> {
        Self::capture_lines(db, stopping, false, None)
    }

    pub(crate) fn capture_for_coverage(db: &Connection, stopping: &dyn Fn() -> bool) -> Result<Self> {
        Self::capture_lines(db, stopping, true, None)
    }

    pub(crate) fn capture_for_comparisons(
        db: &Connection, stopping: &dyn Fn() -> bool,
    ) -> Result<(Self, LinkedReplies)> {
        let mut linked = LinkedReplies::default();
        let book = Self::capture_lines(db, stopping, false, Some(&mut linked))?;
        Ok((book, linked))
    }

    fn capture_lines(
        db: &Connection, stopping: &dyn Fn() -> bool, include_setup: bool,
        mut linked: Option<&mut LinkedReplies>,
    ) -> Result<Self> {
        let mut bytes = 0;
        let mut replies = HashMap::new();
        let mut stmt = db.prepare(
            "SELECT repertoire_id,position_id,id,color,answers,answer_version
             FROM active_cards WHERE kind='opening'",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let target = MissTarget {
                repertoire_id: row.get(0)?,
                position_id: row.get(1)?,
                card_id: row.get(2)?,
                color: row.get(3)?,
                expected_uci: String::new(),
                answer_version: row.get(5)?,
            };
            let answers: String = row.get(4)?;
            bytes += target.repertoire_id.len()
                + target.position_id.len()
                + target.card_id.len()
                + target.answer_version.len()
                + answers.len()
                + 256;
            budget(bytes, stopping)?;
            if let Ok([expected_uci]) = serde_json::from_str::<[String; 1]>(&answers) {
                replies.insert(
                    (target.repertoire_id.clone(), target.position_id.clone()),
                    MissTarget {
                        expected_uci,
                        ..target
                    },
                );
            }
        }
        drop(rows);
        drop(stmt);

        let mut book = Self::default();
        let mut stmt = db.prepare(if include_setup {
            "SELECT repertoire_id,color,id,octet_length(route),start_at FROM active_opening_routes ORDER BY id"
        } else {
            "SELECT repertoire_id,color,id,octet_length(route) FROM active_opening_routes ORDER BY id"
        })?;
        let mut payload = db.prepare_cached(
            "SELECT CASE WHEN octet_length(route)<=?2 THEN route END
             FROM active_opening_routes WHERE id=?1",
        )?;
        let mut lines = stmt.query([])?;
        while let Some(row) = lines.next()? {
            let repertoire: String = row.get(0)?;
            let color: String = row.get(1)?;
            let id: String = row.get(2)?;
            let size = row.get::<_, Option<usize>>(3)?.ok_or(crate::catalog::RouteUnavailable)?;
            bytes += size + repertoire.len() + 128;
            budget(bytes, stopping)?;
            let mut addressed = payload.query((&id, size))?;
            let route = addressed.next()?.ok_or(crate::catalog::RouteUnavailable)?;
            let route: chess::Route = serde_json::from_str(route.get_ref(0)?.as_str()?)?;
            let start_at = if include_setup { row.get(4)? } else { 0 };
            book.add_line(&repertoire, &color, &id, route, (&repertoire, 0..start_at), &replies, None, None, &mut bytes, stopping)?;
        }
        // Linked continuations count as valid choices in both readers.
        // They have no standalone Learning card and cannot own a correction.
        let no_cards = HashMap::new();
        crate::opening_variants::visit_book_routes(db, stopping, |scope, color, route, inherited| {
            let (line, cards) = inherited.as_ref().map_or(("", &no_cards), |source| (source.line, &replies));
            // Only the inherited suffix can carry the base line's setup.
            // Its approach belongs to the variant, even at a different ply.
            let setup = inherited.as_ref().filter(|_| include_setup).map_or((scope, 0..0), |s| {
                let count = s.start_at.min(s.route.moves.len()).saturating_sub(s.base_ply);
                (s.variant, s.game_ply..s.game_ply + count)
            });
            book.add_line(scope, color, line, route, setup, cards, inherited, linked.as_deref_mut(), &mut bytes, stopping)
        })?;
        Ok(book)
    }

    fn add_line(
        &mut self,
        repertoire: &str,
        color: &str,
        line: &str,
        route: chess::Route,
        (setup_owner, setup): (&str, std::ops::Range<usize>),
        replies: &HashMap<Key, MissTarget>,
        inherited: Option<crate::opening_variants::Inherited<'_>>,
        mut linked: Option<&mut LinkedReplies>,
        bytes: &mut usize,
        stopping: &dyn Fn() -> bool,
    ) -> Result<()> {
        let mut board = chess::position(&route.fen)?;
        let root = (color.to_owned(), chess::position_id(&board));
        let mut node = match self.roots.get(&root) {
            Some(&id) => id,
            None => {
                let id = self.new_node();
                self.roots.insert(root, id);
                id
            }
        };
        for (ply, notation) in route.moves.into_iter().enumerate() {
            budget(*bytes, stopping)?;
            let movement = chess::parse_move(&board, &notation)?;
            let uci = chess::uci(movement);
            if let Some(replies) = linked.as_deref_mut()
                && chess::color_name(board.turn()) == color
            {
                let position = chess::position_id(&board);
                if !replies.0.contains_key(&position) {
                    *bytes += position.len() + uci.len() + 128;
                    budget(*bytes, stopping)?;
                }
                replies.0.entry(position).and_modify(|reply| {
                    if reply.as_ref() != Some(&uci) {
                        *reply = None;
                    }
                }).or_insert_with(|| Some(uci.clone()));
            }
            if !self.nodes[node].contains_key(&uci) {
                let next = self.new_node();
                *bytes += 768;
                self.nodes[node].insert(
                    uci.clone(),
                    Edge {
                        next,
                        owner: Owner::Unavailable,
                    },
                );
            }
            let edge = self.nodes[node]
                .get_mut(&uci)
                .expect("registered book edge");
            if setup.contains(&ply) && chess::color_name(board.turn()) == color
                && self.setup.entry(edge.next).or_default().insert(setup_owner.to_owned())
            {
                *bytes += 128 + setup_owner.len();
                budget(*bytes, stopping)?;
            }
            if chess::color_name(board.turn()) == color
                && inherited.as_ref().is_none_or(|s| ply >= s.game_ply && s.base_ply + (ply - s.game_ply) >= s.start_at)
                && let Some(target) =
                    replies.get(&(repertoire.to_owned(), chess::position_id(&board)))
                && target.expected_uci == uci
                && target.color == color
            {
                if matches!(edge.owner, Owner::Unavailable) {
                    *bytes += line.len();
                }
                let witness = if let Some(source) = &inherited {
                    let end = source.base_ply + (ply - source.game_ply) + 1;
                    *bytes += 128 + line.len() + end * 32;
                    budget(*bytes, stopping)?;
                    Some(MissRoute {
                        line: line.to_owned(),
                        root: chess::position_id(&chess::position(&source.route.fen)?),
                        moves: source.route.moves[..end].to_vec(),
                    })
                } else {
                    None
                };
                edge.owner.observe(target, line, witness);
            }
            node = edge.next;
            board.play_unchecked(movement);
        }
        budget(*bytes, stopping)
    }

    /// First missing edge in this validated game, including a move past
    /// the end of a line. Only the exact path supplies setup contributors.
    pub(crate) fn coverage_departure(
        &self,
        start: &Chess,
        learner: Color,
        moves: impl Iterator<Item = String>,
    ) -> Option<CoverageDeparture<'_>> {
        let key = (chess::color_name(learner).to_owned(), chess::position_id(start));
        let mut node = *self.roots.get(&key)?;
        let mut turn = start.turn();
        let mut setup = HashMap::new();
        for (ply, movement) in moves.enumerate() {
            let edges = &self.nodes[node];
            let Some(edge) = edges.get(&movement) else {
                if turn != learner {
                    return Some(CoverageDeparture::Opponent { ply, setup });
                }
                return matches!(sole_owner(edges), Some(Owner::Card(..)))
                    .then_some(CoverageDeparture::LearnerMiss);
            };
            node = edge.next;
            if let Some(owners) = self.setup.get(&node) {
                setup.insert(ply, owners);
            }
            turn = !turn;
        }
        None
    }

    pub fn evaluate(
        &self,
        game: &Mainline,
        learner: Color,
        stopping: &dyn Fn() -> bool,
    ) -> Result<Decision> {
        let mut board = chess::position(game.start())?;
        let key = (
            chess::color_name(learner).into(),
            chess::position_id(&board),
        );
        let mut matched_plies = 0;
        let Some(&root) = self.roots.get(&key) else {
            return Ok(Decision::NoMiss {
                matched_plies,
                reason: "no_book",
                ply: None,
            });
        };
        let mut node = root;
        for (ply, played) in game.moves().enumerate() {
            budget(0, stopping)?;
            let edges = &self.nodes[node];
            if edges.is_empty() {
                break;
            }
            let Some(edge) = edges.get(&played) else {
                if board.turn() != learner {
                    return Ok(Decision::NoMiss {
                        matched_plies,
                        reason: "opponent_departure",
                        ply: Some(ply),
                    });
                }
                if let Some(owner) = sole_owner(edges) {
                    match owner {
                        Owner::Card(target, line, witness) => {
                            return Ok(Decision::Miss {
                                ply,
                                played,
                                target: target.clone(),
                                route: witness.clone().unwrap_or_else(|| MissRoute {
                                    line: line.clone(),
                                    root: key.1,
                                    moves: game.moves().take(ply)
                                        .chain(std::iter::once(target.expected_uci.clone())).collect(),
                                }),
                            });
                        }
                        Owner::Unavailable => {
                            return Ok(Decision::NoMiss {
                                matched_plies,
                                reason: "unavailable_reply",
                                ply: Some(ply),
                            });
                        }
                        Owner::Ambiguous => {}
                    }
                }
                return Ok(Decision::NoMiss {
                    matched_plies,
                    reason: "ambiguous_departure",
                    ply: Some(ply),
                });
            };
            matched_plies += 1;
            node = edge.next;
            let movement = chess::parse_move(&board, &played)?;
            board.play_unchecked(movement);
        }
        Ok(Decision::NoMiss {
            matched_plies,
            reason: "followed_book",
            ply: None,
        })
    }
}

fn budget(bytes: usize, stopping: &dyn Fn() -> bool) -> Result<()> {
    ensure!(
        bytes <= CAPTURE_LIMIT,
        "Authored book exceeds the 32 MiB capture budget."
    );
    ensure!(!stopping(), "Authored book preparation stopped.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{catalog, db::Database};
    use std::time::{Duration, Instant};

    fn route(moves: &[&str]) -> chess::Route {
        chess::Route {
            fen: String::new(),
            moves: moves.iter().map(|m| (*m).into()).collect(),
        }
    }

    fn black_line(db: &Connection, name: &str, moves: &[&str]) -> Result<()> {
        catalog::save_opening(
            db,
            &catalog::OpeningInput {
                name: name.into(),
                color: "black".into(),
                route: route(moves),
                start_at: 0,
            },
            None,
        )?;
        Ok(())
    }

    #[test]
    fn common_book_accepts_either_branch_and_reports_only_the_first_departure() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = Database::init(&temp.path().join("book.sqlite3"))?;
        black_line(&db, "Open Games", &["e2e4", "e7e5", "g1f3", "b8c6"])?;
        black_line(&db, "Caro Kann", &["e2e4", "c7c6", "d2d4", "d7d5"])?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let stopping = || Instant::now() >= deadline;
        let check = |book: &Book, moves: &[&str]| {
            book.evaluate(&Mainline::validate(&route(moves))?, Color::Black, &stopping)
        };
        let book = Book::capture(&db, &stopping)?;
        assert!(matches!(
            check(&book, &["e2e4", "c7c6", "d2d4", "d7d5"])?,
            Decision::NoMiss {
                reason: "followed_book",
                ..
            }
        ));
        assert!(matches!(
            check(&book, &["e2e4", "c7c5", "g1f3", "b8c6"])?,
            Decision::NoMiss {
                reason: "ambiguous_departure",
                ply: Some(1),
                ..
            }
        ));
        assert!(matches!(
            check(&book, &["d2d4", "d7d5", "e2e4", "e7e5"])?,
            Decision::NoMiss {
                reason: "opponent_departure",
                ply: Some(0),
                ..
            }
        ));
        let Decision::Miss { target, ply, .. } = check(&book, &["e2e4", "e7e5", "g1f3", "g8f6"])?
        else {
            panic!("one exact remaining target")
        };
        assert_eq!(ply, 3);
        assert_eq!(target.expected_uci, "b8c6");
        db.execute("UPDATE openings SET name='Display title changed'", [])?;
        let renamed = Book::capture(&db, &stopping)?;
        assert!(matches!(check(&renamed,&["e2e4","e7e5","g1f3","g8f6"])?,
            Decision::Miss {target:renamed,..} if renamed==target));
        Ok(())
    }
}
