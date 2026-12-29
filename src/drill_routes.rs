//! Addressed authored-path and Learning reads for a single drill position.
use crate::chess;
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::{Chess, Position};
use rand::Rng;
use rusqlite::{Connection, OptionalExtension, params};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Root {
    pub repertoire: String,
    pub fen: String,
    pub color: String,
    pub introduced_through: i64,
    basis: Basis,
}

impl Root {
    /// A published final opponent move completes an exact route. It has
    /// no learner reply/version, so it is playback only, never an offer.
    pub(crate) fn terminal_opponent_move(&self, board: &Chess, prefix: &[String]) -> Option<String> {
        if prefix.is_empty() || chess::color_name(board.turn()) == self.color {
            return None;
        }
        let Basis::Exact { path, .. } = &self.basis else {
            return None;
        };
        let [last] = path.strip_prefix(prefix)? else {
            return None;
        };
        Some(last.clone())
    }

    /// Exact recall commits to one published continuation at Start. Other
    /// drills choose incrementally so only the path played so far is known.
    pub(crate) fn check_disclosure(
        &self,
        prefix: &[String],
        withheld: &[String],
        stopped: &dyn Fn() -> bool,
    ) -> Result<()> {
        let route = chess::Route {
            fen: self.fen.clone(),
            moves: match &self.basis {
                Basis::Exact { path, .. } => path.clone(),
                Basis::Repertoire(_) => prefix.to_vec(),
            },
        };
        ensure!(
            !chess::route_crosses_positions(&route, withheld, &|| {
                ensure!(!stopped(), crate::optional_read::Unavailable);
                Ok(())
            })?,
            crate::study_disclosure::OpeningAnswerWithheld
        );
        Ok(())
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
enum Basis {
    Repertoire(RepertoireBasis),
    Exact {
        line: String,
        path: Vec<String>,
        resets: i64,
        route_epoch: i64,
    },
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct RepertoireBasis {
    authored_lines: i64,
    authored_replies: i64,
    resets: i64,
}

fn resets(db: &Connection, repertoire: &str) -> Result<i64> {
    Ok(db.query_row(
        "SELECT coalesce((SELECT revision FROM opening_introduction_resets WHERE repertoire=?1),0)",
        [repertoire],
        |row| row.get(0),
    )?)
}

fn repertoire_basis(db: &Connection, repertoire: &str) -> Result<RepertoireBasis> {
    let (authored_lines, resets) = db.query_row(
        "SELECT coalesce((SELECT revision FROM opening_line_revision WHERE repertoire=?1),0),
                coalesce((SELECT revision FROM opening_introduction_resets WHERE repertoire=?1),0)",
        [repertoire],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(RepertoireBasis {
        authored_lines,
        authored_replies: crate::catalog::authored_reply_revision(db, repertoire)?,
        resets,
    })
}

#[derive(Clone, Debug)]
pub(crate) struct RootCursor {
    basis: RepertoireBasis,
    last_fen: String,
    introduced_through: i64,
    eligible: u64,
    sample: Option<Root>,
}

pub(crate) enum RootPage {
    More(RootCursor),
    Done(Option<Root>),
}

/// One indexed seek skips all lines sharing the previous FEN. Reservoir
/// sampling gives every eligible start equal probability across all pages.
pub(crate) fn root_page(
    db: &Connection,
    repertoire: &str,
    color: &str,
    cursor: Option<RootCursor>,
) -> Result<RootPage> {
    const STARTS_PER_PAGE: usize = 4;
    let basis = repertoire_basis(db, repertoire)?;
    let mut cursor = match cursor {
        Some(cursor) if cursor.basis == basis => cursor,
        _ => RootCursor {
            basis,
            last_fen: String::new(),
            introduced_through: db.query_row(
                "SELECT coalesce(max(sequence),0) FROM opening_introduction_order",
                [],
                |row| row.get(0),
            )?,
            eligible: 0,
            sample: None,
        },
    };
    let mut stmt = db.prepare_cached(
        "SELECT m.drill_root FROM opening_catalog_head h
         CROSS JOIN opening_catalog_line m INDEXED BY opening_catalog_drill
         ON (m.repertoire,m.color,m.generation)=(h.repertoire,h.color,h.generation)
         WHERE (h.repertoire,h.color)=(?1,?2) AND m.drill_root>?3
         ORDER BY m.drill_root LIMIT 1",
    )?;
    for _ in 0..STARTS_PER_PAGE {
        let fen: Option<String> = stmt
            .query_row((repertoire, color, &cursor.last_fen), |row| row.get(0))
            .optional()?;
        let Some(fen) = fen else {
            return Ok(RootPage::Done(cursor.sample));
        };
        cursor.last_fen = fen.clone();
        let root = Root {
            repertoire: repertoire.to_owned(),
            fen,
            color: color.to_owned(),
            basis: Basis::Repertoire(cursor.basis.clone()),
            introduced_through: cursor.introduced_through,
        };
        if !moves(db, repertoire, &root, &[])?.is_empty() {
            cursor.eligible += 1;
            if rand::rng().random_range(0..cursor.eligible) == 0 {
                cursor.sample = Some(root);
            }
        }
    }
    Ok(RootPage::More(cursor))
}

/// Read one published canonical path by its owning repertoire, color and saved line.
pub(crate) fn exact_path(
    db: &Connection,
    repertoire: &str,
    color: &str,
    line: &str,
) -> Result<Option<(String, Vec<String>)>> {
    let content = db
        .query_row(
            "SELECT m.drill_root,m.drill_path FROM opening_catalog_head h
             CROSS JOIN opening_catalog_line m
             ON (m.repertoire,m.color,m.generation)=(h.repertoire,h.color,h.generation)
             WHERE (h.repertoire,h.color,m.line)=(?1,?2,?3)
               AND m.drill_root IS NOT NULL AND octet_length(m.drill_path)<=?4",
            (repertoire, color, line, chess::MAX_PLIES * 8 + 2),
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    let Some((fen, path)) = content else {
        return Ok(None);
    };
    let path: Vec<String> = serde_json::from_str(&path)?;
    ensure!(path.len() <= chess::MAX_PLIES, "Invalid drill route");
    Ok(Some((fen, path)))
}

/// Recall reaches the position after an introduced learner move. To play
/// a nonterminal opponent move it also needs the following learner reply.
pub(crate) fn review_reaches(
    db: &Connection,
    repertoire: &str,
    color: &str,
    path: &[String],
    anchor: usize,
    stopped: &dyn Fn() -> bool,
) -> Result<bool> {
    let mut board = Chess::default();
    let mut any = false;
    for (ply, token) in path.iter().enumerate() {
        ensure!(!stopped(), crate::optional_read::Unavailable);
        if chess::color_name(board.turn()) == color {
            let Some((answers, _)) =
                introduced_answers(db, repertoire, color, &board, i64::MAX)?
            else {
                return Ok(false);
            };
            if !answers.contains(token) {
                return Ok(false);
            }
            any = true;
            if ply + 1 >= anchor {
                return Ok(true);
            }
        }
        let movement = chess::parse_move(&board, token)?;
        board.play_unchecked(movement);
    }
    Ok(any && anchor <= path.len())
}

pub(crate) fn exact_root(
    db: &Connection,
    repertoire: &str,
    color: &str,
    line: &str,
) -> Result<Option<Root>> {
    let Some((fen, path)) = exact_path(db, repertoire, color, line)? else {
        return Ok(None);
    };
    let root = Root {
        repertoire: repertoire.to_owned(),
        color: color.to_owned(),
        fen,
        introduced_through: db.query_row(
            "SELECT coalesce(max(sequence),0) FROM opening_introduction_order",
            [],
            |row| row.get(0),
        )?,
        basis: Basis::Exact {
            line: line.to_owned(),
            path,
            resets: resets(db, repertoire)?,
            route_epoch: crate::opening_catalog::line_epoch(db, line)?.ok_or_else(|| anyhow::anyhow!("Unavailable Drill line"))?,
        },
    };
    Ok((!moves(db, repertoire, &root, &[])?.is_empty()).then_some(root))
}

pub(crate) fn current(db: &Connection, repertoire: &str, issued: &Root) -> Result<bool> {
    match &issued.basis {
        Basis::Repertoire(basis) => Ok(&repertoire_basis(db, repertoire)? == basis),
        Basis::Exact {
            line,
            path,
            resets: issued_resets,
            route_epoch,
        } => Ok(resets(db, repertoire)? == *issued_resets
            && crate::opening_catalog::line_epoch(db, line)? == Some(*route_epoch)
            && exact_path(db, repertoire, &issued.color, line)?
                .is_some_and(|(fen, active_path)| fen == issued.fen && active_path == *path)),
    }
}

/// Selected-line recall tolerates unrelated edits, so pin the selected
/// reply's own publication lifetime in addition to its answer version.
pub(crate) fn selected_reply_epoch(
    db: &Connection, root: &Root, board: &Chess, version: &str,
) -> Result<Option<i64>> {
    if !matches!(&root.basis, Basis::Exact { .. }) {
        // Color recall already pins the entire repertoire revision.
        return Ok(None);
    }
    Ok(db.query_row(
        "SELECT r.epoch FROM active_opening_position c
         JOIN current_opening_catalog_reply r ON r.card=c.id
         WHERE (c.repertoire_id,c.color,c.position_id,c.answer_version)=(?1,?2,?3,?4)",
        (&root.repertoire, &root.color, chess::position_id(board), version),
        |row| row.get(0),
    ).optional()?)
}

pub(crate) fn current_reply(
    db: &Connection,
    root: &Root,
    board: &Chess,
    version: &str,
) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM active_opening_position c
            JOIN opening_introduction_order i ON i.card=c.id AND i.version=c.answer_version AND i.repertoire=c.repertoire_id
            WHERE (c.repertoire_id,c.color,c.position_id)=(?1,?2,?3)
              AND i.sequence<=?4 AND c.answer_version=?5
        )",
        (&root.repertoire, &root.color, chess::position_id(board), root.introduced_through, version),
        |row| row.get(0),
    )?)
}

// Canonical UCI tokens contain no JSON escapes. All paths that start with
// this exact token end here (']') or continue (',') after its closing quote.
fn has_prefix(db: &Connection, repertoire: &str, root: &Root, path: &[String]) -> Result<bool> {
    if let Basis::Exact { path: exact, .. } = &root.basis {
        return Ok(exact.starts_with(path));
    }
    let mut key = serde_json::to_string(path)?;
    key.pop();
    let upper = format!("{key}~");
    let mut exists = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM opening_catalog_head h
      CROSS JOIN opening_catalog_line m INDEXED BY opening_catalog_drill
      ON (m.repertoire,m.color,m.generation)=(h.repertoire,h.color,h.generation)
      WHERE (h.repertoire,h.color,m.drill_root)=(?1,?5,?2)
      AND m.drill_path>=?3 AND m.drill_path<?4)",
    )?;
    Ok(
        exists.query_row(params![repertoire, root.fen, key, upper, root.color], |r| {
            r.get(0)
        })?,
    )
}

pub(crate) struct Move {
    pub uci: String,
    // The introduced learner answer at this move, or after it for an opponent move.
    pub answer_version: String,
}

fn introduced_answers(
    db: &Connection,
    repertoire: &str,
    color: &str,
    board: &Chess,
    through: i64,
) -> Result<Option<(Vec<String>, String)>> {
    let mut introduced = db.prepare_cached(
        "SELECT c.answers,i.version
        FROM active_opening_position c
        JOIN opening_introduction_order i ON i.card=c.id AND i.version=c.answer_version AND i.repertoire=c.repertoire_id
        WHERE (c.repertoire_id,c.color,c.position_id)=(?1,?2,?3) AND i.sequence<=?4",
    )?;
    let answers: Option<(String, String)> = introduced
        .query_row(
            params![
                repertoire,
                color,
                chess::position_id(board),
                through
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    answers.map(|(json, version)| Ok((serde_json::from_str(&json)?, version))).transpose()
}

fn replies(
    db: &Connection,
    repertoire: &str,
    root: &Root,
    board: &Chess,
    path: &mut Vec<String>,
) -> Result<Vec<Move>> {
    let answers = introduced_answers(db, repertoire, &root.color, board, root.introduced_through)?;
    let Some((answers, answer_version)) = answers else {
        return Ok(vec![]);
    };
    let mut valid = Vec::new();
    for answer in answers {
        chess::parse_move(board, &answer)?;
        path.push(answer.clone());
        if has_prefix(db, repertoire, root, path)? {
            valid.push(Move {
                uci: answer,
                answer_version: answer_version.clone(),
            });
        }
        path.pop();
    }
    Ok(valid)
}

pub(crate) fn moves(
    db: &Connection,
    repertoire: &str,
    root: &Root,
    prefix: &[String],
) -> Result<Vec<Move>> {
    ensure!(prefix.len() <= chess::MAX_PLIES, "invalid drill route");
    let mut path = prefix.to_vec();
    let mut board = chess::position(&root.fen)?;
    for movement in prefix {
        let mv = chess::parse_move(&board, movement)?;
        board.play_unchecked(mv);
    }
    if chess::color_name(board.turn()) == root.color {
        return replies(db, repertoire, root, &board, &mut path);
    }
    let mut eligible = Vec::new();
    for mv in board.legal_moves() {
        let movement = chess::uci(mv);
        path.push(movement.clone());
        if has_prefix(db, repertoire, root, &path)? {
            let mut after = board.clone();
            after.play_unchecked(mv);
            if let Some(reply) = replies(db, repertoire, root, &after, &mut path)?
                .into_iter()
                .next()
            {
                eligible.push(Move {
                    uci: movement,
                    answer_version: reply.answer_version,
                });
            }
        }
        path.pop();
    }
    eligible.sort_by(|a, b| a.uci.cmp(&b.uci));
    Ok(eligible)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{catalog, db::Database};

    fn root(db: &Connection, repertoire: &str, color: &str) -> Result<Option<Root>> {
        let mut cursor = None;
        loop {
            match root_page(db, repertoire, color, cursor)? {
                RootPage::Done(root) => return Ok(root),
                RootPage::More(next) => cursor = Some(next),
            }
        }
    }

    #[test]
    fn introduced_frontier_is_pinned_and_reset_invalidates_the_route() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("drill");
        let db = Database::predecessor(&path, 39)?;
        let input = catalog::OpeningInput {
            name: "French".into(),
            color: "black".into(),
            start_at: 0,
            route: chess::Route {
                fen: "".into(),
                moves: ["e2e4", "e7e6", "d2d4", "d7d5"].map(String::from).to_vec(),
            },
        };
        // Imported books may have a repertoire identity distinct from every line id.
        let repertoire = String::from("imported-french");
        catalog::save_opening(&db, &input, Some(&repertoire))?;
        db.execute(
            "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE answers='[\"e7e6\"]'",
            [],
        )?;
        // A predecessor may contain unversioned content. It remains valid
        // Learning history, but cannot identify an introduced authored reply.
        db.execute_batch(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers,repertoire_id)
            VALUES ('legacy','opening','Retained','black','initial','legacy','[]','legacy');
            INSERT INTO learning VALUES ('legacy',1,1,1,2);
            INSERT INTO cards(id,kind,title,color,fen,position_id,answers,answer_version,repertoire_id)
            VALUES ('unowned','opening','Retained','black','initial','unowned','[]','v1','old');
            UPDATE cards SET repertoire_id=NULL WHERE id='unowned';
            INSERT INTO learning VALUES ('unowned',1,1,1,2)",
        )?;
        drop(db);
        Database::migrate_games(&path)?;
        let db = Database::init(&path)?;
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM learning WHERE card_id='legacy'",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            1
        );
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM opening_introduction_order WHERE card='legacy'",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            0
        );
        db.execute_batch(
            "DELETE FROM learning WHERE card_id='legacy';
            INSERT INTO learning VALUES ('legacy',1,1,1,2)",
        )?;
        db.execute_batch(
            "DELETE FROM learning WHERE card_id='unowned';
            INSERT INTO learning VALUES ('unowned',1,1,1,2);
            DELETE FROM learning WHERE card_id='unowned'",
        )?;
        let issued = root(&db, &repertoire, "black")?.unwrap();
        assert_eq!(
            moves(&db, &repertoire, &issued, &[])?
                .into_iter()
                .map(|movement| movement.uci)
                .collect::<Vec<_>>(),
            ["e2e4"]
        );
        let through = ["e2e4".to_owned(), "e7e6".to_owned()];
        assert!(moves(&db, &repertoire, &issued, &through)?.is_empty());
        db.execute(
            "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE answers='[\"d7d5\"]'",
            [],
        )?;
        assert!(current(&db, &repertoire, &issued)?);
        assert!(moves(&db, &repertoire, &issued, &through)?.is_empty());
        let fresh = root(&db, &repertoire, "black")?.unwrap();
        assert_eq!(
            moves(&db, &repertoire, &fresh, &through)?
                .into_iter()
                .map(|movement| movement.uci)
                .collect::<Vec<_>>(),
            ["d2d4"]
        );
        db.execute("DELETE FROM learning", [])?;
        assert!(!current(&db, &repertoire, &fresh)?);
        assert!(root(&db, &repertoire, "black")?.is_none());
        Ok(())
    }
    #[test]
    fn transposed_opponent_positions_keep_their_authored_paths_and_skip_locked_roots() -> Result<()>
    {
        let directory = tempfile::tempdir()?;
        let db = Database::init(&directory.path().join("drill"))?;
        let save = |fen: &str, moves: &[&str]| {
            catalog::save_opening(
                &db,
                &catalog::OpeningInput {
                    name: "Routes".into(),
                    color: "white".into(),
                    start_at: 0,
                    route: chess::Route {
                        fen: fen.into(),
                        moves: moves.iter().map(|s| s.to_string()).collect(),
                    },
                },
                Some("routes"),
            )
        };
        let a = ["e2e4", "d7d5", "b1c3", "g8f6", "f1c4", "c7c5", "d2d3"];
        let b = ["e2e4", "g8f6", "b1c3", "d7d5", "f1c4", "e7e5", "d2d3"];
        save("", &a)?;
        save("", &b)?;
        db.execute("INSERT INTO learning SELECT id,1,1,1,2 FROM cards", [])?;
        for fullmove in 1..=17 {
            save(
                &format!("r3k2r/8/8/8/8/8/8/R3K2R w KQkq - 0 {fullmove}"),
                &["e1g1"],
            )?;
        }
        assert!(matches!(
            root_page(&db, "routes", "white", None)?,
            RootPage::More(_)
        ));
        let issued = root(&db, "routes", "white")?.unwrap();
        assert_eq!(issued.fen, chess::fen(&Chess::default()));
        for path in [a, b] {
            let through: Vec<_> = path[..5].iter().map(|s| s.to_string()).collect();
            assert_eq!(
                moves(&db, "routes", &issued, &through)?
                    .into_iter()
                    .map(|movement| movement.uci)
                    .collect::<Vec<_>>(),
                [path[5]]
            );
        }
        Ok(())
    }
}
