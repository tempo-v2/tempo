//! Addressed authored-path and Learning reads for a single drill position.
use crate::chess;
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::{Chess, Position};
use rand::seq::IndexedRandom;
use rusqlite::{Connection, OptionalExtension, params};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Root {
    pub fen: String,
    pub color: String,
    pub introduced_through: i64,
    basis: Basis,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct Basis {
    authored_lines: i64,
    authored_replies: i64,
    resets: i64,
}

fn basis(db: &Connection, repertoire: &str) -> Result<Basis> {
    let (authored_lines, resets) = db.query_row(
        "SELECT coalesce((SELECT revision FROM opening_line_revision WHERE repertoire=?1),0),
                coalesce((SELECT revision FROM opening_introduction_resets WHERE repertoire=?1),0)",
        [repertoire],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(Basis {
        authored_lines,
        authored_replies: crate::catalog::authored_reply_revision(db, repertoire)?,
        resets,
    })
}

pub(crate) fn root(db: &Connection, repertoire: &str, color: &str) -> Result<Option<Root>> {
    // Skip all sibling lines with the same starting FEN in a single indexed seek.
    const MAX_STARTS: usize = 16;
    let mut stmt = db.prepare_cached(
        "SELECT drill_root FROM openings INDEXED BY drill_authored_prefix
         WHERE repertoire_id=?1 AND color=?2 AND archived=0 AND alias_of IS NULL AND drill_root>?3
         ORDER BY drill_root LIMIT 1",
    )?;
    let mut starts: Vec<String> = Vec::new();
    while let Some(fen) = stmt
        .query_row(
            (
                repertoire,
                color,
                starts.last().map(String::as_str).unwrap_or(""),
            ),
            |r| r.get(0),
        )
        .optional()?
    {
        ensure!(
            starts.len() < MAX_STARTS,
            "Drill supports up to {MAX_STARTS} starting positions per repertoire"
        );
        starts.push(fen);
    }
    if starts.is_empty() {
        return Ok(None);
    }
    let basis = basis(db, repertoire)?;
    let introduced_through = db.query_row(
        "SELECT coalesce(max(sequence),0) FROM opening_introduction_order",
        [],
        |row| row.get(0),
    )?;
    let multiple = starts.len() > 1;
    let mut eligible = Vec::new();
    for fen in starts {
        let root = Root {
            fen,
            color: color.to_owned(),
            basis: basis.clone(),
            introduced_through,
        };
        if !multiple || !moves(db, repertoire, &root, &[])?.is_empty() {
            eligible.push(root);
        }
    }
    Ok(eligible.choose(&mut rand::rng()).cloned())
}

pub(crate) fn current(db: &Connection, repertoire: &str, issued: &Root) -> Result<bool> {
    Ok(basis(db, repertoire)? == issued.basis)
}

// Canonical UCI tokens contain no JSON escapes. All paths that start with
// this exact token end here (']') or continue (',') after its closing quote.
fn has_prefix(db: &Connection, repertoire: &str, root: &Root, path: &[String]) -> Result<bool> {
    let mut key = serde_json::to_string(path)?;
    key.pop();
    let upper = format!("{key}~");
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM openings INDEXED BY drill_authored_prefix
      WHERE repertoire_id=?1 AND drill_root=?2 AND color=?5 AND archived=0 AND alias_of IS NULL
      AND drill_path>=?3 AND drill_path<?4)",
        params![repertoire, root.fen, key, upper, root.color],
        |r| r.get(0),
    )?)
}

fn replies(
    db: &Connection,
    repertoire: &str,
    root: &Root,
    board: &Chess,
    path: &mut Vec<String>,
) -> Result<Vec<String>> {
    let answers: Option<String> = db.query_row(
        "SELECT c.answers
        FROM active_cards c JOIN opening_introduction_order i ON i.card=c.id AND i.version=c.answer_version
        WHERE c.kind='opening' AND c.repertoire_id=?1 AND c.position_id=?2 AND i.sequence<=?3",
        params![repertoire, chess::position_id(board), root.introduced_through],
        |row| row.get(0),
    ).optional()?;
    let Some(answers) = answers else {
        return Ok(vec![]);
    };
    let mut valid = Vec::new();
    for answer in serde_json::from_str::<Vec<String>>(&answers)? {
        chess::parse_move(board, &answer)?;
        path.push(answer.clone());
        if has_prefix(db, repertoire, root, path)? {
            valid.push(answer);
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
) -> Result<Vec<String>> {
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
            if !replies(db, repertoire, root, &after, &mut path)?.is_empty() {
                eligible.push(movement);
            }
        }
        path.pop();
    }
    eligible.sort();
    Ok(eligible)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{catalog, db::Database};

    #[test]
    fn introduced_frontier_is_pinned_and_reset_invalidates_the_route() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("drill");
        let db = Database::predecessor(&path, 38)?;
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
        drop(db);
        Database::migrate_games(&path)?;
        let db = Database::init(&path)?;
        let issued = root(&db, &repertoire, "black")?.unwrap();
        assert_eq!(moves(&db, &repertoire, &issued, &[])?, ["e2e4"]);
        let through = ["e2e4".to_owned(), "e7e6".to_owned()];
        assert!(moves(&db, &repertoire, &issued, &through)?.is_empty());
        db.execute(
            "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE answers='[\"d7d5\"]'",
            [],
        )?;
        assert!(current(&db, &repertoire, &issued)?);
        assert!(moves(&db, &repertoire, &issued, &through)?.is_empty());
        let fresh = root(&db, &repertoire, "black")?.unwrap();
        assert_eq!(moves(&db, &repertoire, &fresh, &through)?, ["d2d4"]);
        db.execute("DELETE FROM learning", [])?;
        assert!(!current(&db, &repertoire, &fresh)?);
        let reset = root(&db, &repertoire, "black")?.unwrap();
        assert!(moves(&db, &repertoire, &reset, &[])?.is_empty());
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
        save("r3k2r/8/8/8/8/8/8/R3K2R w KQkq - 0 1", &["e1g1"])?;
        let issued = root(&db, "routes", "white")?.unwrap();
        assert_eq!(issued.fen, chess::fen(&Chess::default()));
        for path in [a, b] {
            let through: Vec<_> = path[..5].iter().map(|s| s.to_string()).collect();
            assert_eq!(moves(&db, "routes", &issued, &through)?, [path[5]]);
        }
        Ok(())
    }
}
