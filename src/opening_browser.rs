//! Read the published, standard-start book by exact canonical move order.
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::{catalog, chess, db, optional_read::Unavailable};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    dataset: String,
    choice_color: Option<String>,
    projection: Option<Projection>,
    moves: Vec<String>,
    book: Option<Address>,
    after: Option<Address>,
    line_after: Option<LineCursor>,
    disclosure_basis: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Projection {
    Prefix,
}

impl Input {
    pub(crate) fn matches_dataset(&self, db: &Connection) -> Result<bool> {
        Ok(self.dataset == db::dataset(db)?)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Address {
    id: String,
    color: String,
}

impl Address {
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.id.is_empty()
                && self.id.len() <= 128
                && matches!(self.color.as_str(), "white" | "black"),
            "Invalid repertoire address"
        );
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
struct LineCursor {
    path: String,
    id: String,
    revision: i64,
}

#[derive(Serialize)]
struct Line {
    id: String,
    name: String,
    moves: Vec<String>,
}

#[derive(Serialize)]
pub(crate) struct Book {
    repertoire: catalog::Repertoire,
    matched: Option<usize>,
    next: Vec<String>,
    lines: Vec<Line>,
    more_lines: Option<LineCursor>,
    spar_basis: Option<String>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum View {
    Page {
        books: Vec<Book>,
        more_books: bool,
        replies_withheld: bool,
        disclosure_basis: String,
    },
    Prefix { matched: Option<usize>, next: Vec<String>, spar_basis: String, disclosure_basis: String },
    OtherDataset,
    MissingBook,
    Changed,
}

// A conservative authoring/disclosure snapshot for saving a disclosed prefix.
fn spar_basis(db: &Connection, book: &Address, withheld: &[String]) -> Result<String> {
    let basis = (
        &book.id, &book.color, catalog::game_review_revision(db, &book.id, &book.color)?,
        crate::opening_disclosure::basis(withheld),
    );
    Ok(blake3::hash(&serde_json::to_vec(&basis)?).to_hex().to_string())
}

pub(crate) fn verify_spar_prefix(
    db: &Connection, repertoire: &str, color: &str, moves: &[String],
    basis: &str, withheld: &[String],
) -> Result<()> {
    let book = Address { id: repertoire.into(), color: color.into() };
    book.validate()?;
    let route = chess::Route { fen: chess::fen(&chess::position("")?), moves: moves.to_vec() };
    let message = "Saved route changed or is unavailable. Refresh the route and try again.";
    ensure!(basis == spar_basis(db, &book, withheld)?, message);
    ensure!((1..=64).contains(&moves.len()), message);
    ensure!(disclosed_plies(&route, withheld, &|| false)? == moves.len(), message);
    ensure!(has_path(db, &book, &route.fen, &path_key(moves)?)?, message);
    Ok(())
}

fn path_key(moves: &[String]) -> Result<String> {
    let mut key = serde_json::to_string(moves)?;
    key.pop();
    Ok(key)
}

// The same inclusive/exclusive canonical JSON bounds used for authored Drill
// paths. Only the Catalog generation supplies membership.
fn has_path(db: &Connection, book: &Address, root: &str, key: &str) -> Result<bool> {
    let mut query = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM opening_catalog_head h
         CROSS JOIN opening_catalog_line m INDEXED BY opening_catalog_drill
         ON (m.repertoire,m.color,m.generation)=(h.repertoire,h.color,h.generation)
         WHERE (h.repertoire,h.color,m.drill_root)=(?1,?2,?3)
           AND m.drill_path>=?4 AND m.drill_path<?5)",
    )?;
    Ok(
        query.query_row((&book.id, &book.color, root, key, format!("{key}~")), |r| {
            r.get(0)
        })?,
    )
}

fn longest(
    db: &Connection,
    book: &Address,
    root: &str,
    moves: &[String],
    stopped: &dyn Fn() -> bool,
) -> Result<Option<usize>> {
    if !has_path(db, book, root, "[")? {
        return Ok(None);
    }
    let (mut low, mut high) = (0, moves.len() + 1);
    while high - low > 1 {
        ensure!(!stopped(), Unavailable);
        let pivot = (low + high) / 2;
        if has_path(db, book, root, &path_key(&moves[..pivot])?)? {
            low = pivot;
        } else {
            high = pivot;
        }
    }
    Ok(Some(low))
}

fn next_moves(tx: &Connection, address: &Address, route: &chess::Route, ply: usize,
    stopped: &dyn Fn() -> bool) -> Result<Vec<String>> {
    let mut next = Vec::new();
    let board = chess::board_at(route, ply)?;
    let mut path = route.moves[..ply].to_vec();
    for movement in chess::legal(&board) {
        ensure!(!stopped(), Unavailable);
        path.push(movement);
        if has_path(tx, address, &route.fen, &path_key(&path)?)? {
            next.push(path.last().expect("candidate was appended").clone());
        }
        path.pop();
    }
    Ok(next)
}

// The public tape stops at the first protected decision. A supplied guess
// never changes the Catalog query beyond that point.
fn disclosed_plies(
    route: &chess::Route,
    withheld: &[String],
    stopped: &dyn Fn() -> bool,
) -> Result<usize> {
    let mut end = route.moves.len();
    chess::visit_route(route, |ply, board, movement| {
        ensure!(!stopped(), Unavailable);
        ensure!(chess::uci(movement) == route.moves[ply], "Expected canonical moves");
        if ply < end && !withheld.is_empty() && withheld.contains(&chess::position_id(board)) {
            end = ply;
        }
        Ok(())
    })?;
    Ok(end)
}

fn cursor_visible(
    cursor: &LineCursor,
    root: &str,
    withheld: &[String],
    stopped: &dyn Fn() -> bool,
) -> Result<bool> {
    if withheld.is_empty() {
        return Ok(true);
    }
    let Ok(moves) = serde_json::from_str(&cursor.path) else {
        return Ok(false);
    };
    let route = chess::Route { fen: root.into(), moves };
    match disclosed_plies(&route, withheld, stopped) {
        Ok(end) => Ok(end == route.moves.len()),
        Err(error) if error.is::<Unavailable>() => Err(error),
        Err(_) => Ok(false),
    }
}

fn lines(
    db: &Connection,
    book: &catalog::Repertoire,
    root: &str,
    key: &str,
    after: Option<&LineCursor>,
    limit: usize,
    withheld: &[String],
    stopped: &dyn Fn() -> bool,
) -> Result<(Vec<Line>, Option<LineCursor>)> {
    let mut query = db.prepare_cached(
        "SELECT m.drill_path,m.line FROM opening_catalog_head h
         CROSS JOIN opening_catalog_line m INDEXED BY opening_catalog_drill
         ON (m.repertoire,m.color,m.generation)=(h.repertoire,h.color,h.generation)
         WHERE (h.repertoire,h.color,m.drill_root)=(?1,?2,?3)
           AND m.drill_path>=?4 AND m.drill_path<?5
           AND (m.drill_path,m.line)>(?6,?7)
         ORDER BY m.drill_path,m.line LIMIT 1",
    )?;
    let upper = format!("{key}~");
    let (mut tail_path, mut tail_id) = after
        .map(|tail| (tail.path.clone(), tail.id.clone()))
        .unwrap_or_default();
    let mut result = Vec::new();
    // The same number of candidates as an ordinary page. Skip a whole
    // protected prefix at once, and expose only its already public tape as
    // the continuation cursor. A raw affected route/ID never leaves Catalog.
    for _ in 0..=limit {
        ensure!(!stopped(), Unavailable);
        let Some((path, id)): Option<(String, String)> = query.query_row(
            (&book.id, &book.color, root, key.max(&tail_path), &upper, &tail_path, &tail_id),
            |r| Ok((r.get(0)?, r.get(1)?))
        ).optional()? else {
            return Ok((result, None));
        };
        let route = chess::Route { fen: root.into(), moves: serde_json::from_str(&path)? };
        if !withheld.is_empty() {
            let end = disclosed_plies(&route, withheld, stopped)?;
            if end < route.moves.len() {
                // '[' is the key for the empty tape. Its complete array is
                // '[]', so this also jumps past every protected initial reply.
                // The exact terminal tape sorts after its descendants and is
                // kept out of the skipped interval via the ']' upper bound.
                tail_path = format!("{}]", path_key(&route.moves[..end])?);
                tail_id.clear();
                continue;
            }
        }
        if result.len() == limit {
            break;
        }
        let name = db.query_row(
            "SELECT name FROM published_opening_payloads WHERE id=?1",
            [&id], |r| r.get(0),
        )?;
        result.push(Line { id: id.clone(), name, moves: route.moves });
        tail_path = path;
        tail_id = id;
    }
    Ok((result, Some(LineCursor { path: tail_path, id: tail_id, revision: 0 })))
}

fn disclosed_label(mut repertoire: catalog::Repertoire, withheld: &[String]) -> catalog::Repertoire {
    if !withheld.is_empty() {
        repertoire.example_line = "Repertoire".into();
    }
    repertoire
}

pub(crate) fn read(
    tx: &Connection,
    input: Input,
    withheld: &[String],
    stopped: &dyn Fn() -> bool,
) -> Result<View> {
    ensure!(
        !input.dataset.is_empty() && input.dataset.len() <= 64,
        "Invalid profile"
    );
    if let Some(book) = &input.book {
        book.validate()?;
    }
    if let Some(after) = &input.after {
        after.validate()?;
    }
    if let Some(after) = &input.line_after {
        ensure!(
            input.book.is_some() && after.id.len() <= 128 && after.path.len() <= 8192,
            "Invalid line page"
        );
    }
    let disclosure_basis = crate::opening_disclosure::basis(withheld);
    if (input.after.is_some() || input.line_after.is_some())
        && input.disclosure_basis.as_deref() != Some(disclosure_basis.as_str())
    {
        return Ok(View::Changed);
    }
    if input.projection.is_some() {
        ensure!(input.book.is_some() && input.after.is_none() && input.line_after.is_none()
            && input.choice_color.is_none() && input.moves.len() <= 64, "Invalid prefix request");
    }
    if let Some(color) = &input.choice_color {
        use pgn_reader::shakmaty::Color;
        ensure!(input.book.is_none() && input.line_after.is_none() && input.moves.is_empty(),
            "Invalid repertoire choices");
        let side = match color.as_str() {
            "white" => Color::White,
            "black" => Color::Black,
            _ => anyhow::bail!("Invalid practice color"),
        };
        let after = input.after.map_or_else(String::new, |address| address.id);
        let choices = catalog::repertoire_page(tx, catalog::RepertoireSelection::LearnerColor {
            after, color: side,
        })?;
        let more_books = choices.len() == 50;
        let books = choices.into_iter().map(|repertoire| Book {
            repertoire: disclosed_label(repertoire, withheld), matched: None,
            next: Vec::new(), lines: Vec::new(), more_lines: None, spar_basis: None,
        }).collect();
        return Ok(View::Page { books, more_books, replies_withheld: false, disclosure_basis });
    }
    let start = chess::position("")?;
    let mut route = chess::Route {
        fen: chess::fen(&start),
        moves: input.moves,
    };
    let end = disclosed_plies(&route, withheld, stopped)?;
    route.moves.truncate(end);
    let replies_withheld = !withheld.is_empty()
        && withheld.contains(&chess::position_id(&chess::board_at(&route, end)?));
    if let Some(Projection::Prefix) = input.projection {
        let book = input.book.expect("prefix requires an addressed book");
        let matched = longest(tx, &book, &route.fen, &route.moves, stopped)?;
        let next = if matched == Some(end) && !replies_withheld && end < 64 {
            next_moves(tx, &book, &route, end, stopped)?
        } else {
            Vec::new()
        };
        return Ok(View::Prefix { matched, next, spar_basis: spar_basis(tx, &book, withheld)?, disclosure_basis });
    }
    let selected = input.book.is_some();
    let repertoires = if let Some(book) = &input.book {
        let Some(book) = catalog::repertoire(tx, &book.id, &book.color)? else {
            return Ok(View::MissingBook);
        };
        vec![book]
    } else {
        let (id, color) = input
            .after
            .as_ref()
            .map_or(("", ""), |a| (a.id.as_str(), a.color.as_str()));
        catalog::repertoire_page(
            tx,
            catalog::RepertoireSelection::All {
                after: id.to_owned(),
                after_color: color.to_owned(),
            },
        )?
    };
    let more_books = !selected && repertoires.len() == 50;
    let mut books = Vec::new();
    for repertoire in repertoires {
        ensure!(!stopped(), Unavailable);
        let address = Address {
            id: repertoire.id.clone(),
            color: repertoire.color.clone(),
        };
        let matched = longest(tx, &address, &route.fen, &route.moves, stopped)?;
        let mut next = Vec::new();
        let mut examples = Vec::new();
        let mut more_lines = None;
        if let Some(ply) = matched.filter(|&ply| selected || ply == route.moves.len()) {
            let key = path_key(&route.moves[..ply])?;
            if selected {
                let revision =
                    catalog::game_review_revision(tx, &repertoire.id, &repertoire.color)?;
                if let Some(cursor) = &input.line_after {
                    if cursor.revision != revision || !cursor_visible(cursor, &route.fen, withheld, stopped)? {
                        return Ok(View::Changed);
                    }
                }
                // At an earlier public departure the next moves remain public.
                if !replies_withheld || ply < end {
                    next = next_moves(tx, &address, &route, ply, stopped)?;
                }
                (examples, more_lines) = lines(
                    tx,
                    &repertoire,
                    &route.fen,
                    &key,
                    input.line_after.as_ref(),
                    20,
                    withheld,
                    stopped,
                )?;
                if let Some(cursor) = &mut more_lines {
                    cursor.revision = revision;
                }
            } else {
                (examples, _) = lines(tx, &repertoire, &route.fen, &key, None, 1, withheld, stopped)?;
            }
        }
        books.push(Book {
            repertoire: disclosed_label(repertoire, withheld),
            matched,
            next,
            lines: examples,
            more_lines,
            spar_basis: if selected { Some(spar_basis(tx, &address, withheld)?) } else { None },
        });
    }
    Ok(View::Page { books, more_books, replies_withheld, disclosure_basis })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AnchorInput {
    dataset: String,
    book: Address,
    moves: Vec<String>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Anchor {
    Withheld,
    Branch { start_at: usize },
    Covered,
    OtherDataset,
}

impl AnchorInput {
    pub(crate) fn matches_dataset(&self, db: &Connection) -> Result<bool> {
        Ok(self.dataset == db::dataset(db)?)
    }
}

pub(crate) fn anchor(
    tx: &Connection,
    input: AnchorInput,
    withheld: &[String],
    stopped: &dyn Fn() -> bool,
) -> Result<Anchor> {
    use pgn_reader::shakmaty::Position;
    input.book.validate()?;
    let route = chess::Route {
        fen: chess::fen(&chess::position("")?),
        moves: input.moves,
    };
    if disclosed_plies(&route, withheld, stopped)? < route.moves.len() {
        return Ok(Anchor::Withheld);
    }
    catalog::existing_repertoire(tx, &input.book.id, &input.book.color)?;
    let start_at = match longest(tx, &input.book, &route.fen, &route.moves, stopped)? {
        None => 0,
        Some(ply) if ply == route.moves.len() => return Ok(Anchor::Covered),
        Some(ply) => {
            let board = chess::board_at(&route, ply)?;
            ply + usize::from(chess::color_name(board.turn()) != input.book.color)
        }
    };
    Ok(Anchor::Branch { start_at })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConflictInput {
    dataset: String,
    book: Address,
    moves: Vec<String>,
    start_at: usize,
}

impl ConflictInput {
    pub(crate) fn matches_dataset(&self, db: &Connection) -> Result<bool> {
        Ok(self.dataset == crate::db::dataset(db)?)
    }
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum ConflictView {
    Clear,
    Withheld,
    OtherDataset,
    Conflict {
        ply: usize,
        saved: String,
        proposed: String,
        witness: Option<Witness>,
    },
}

#[derive(Serialize)]
pub(crate) struct Witness {
    line_id: String,
    ply: usize,
    revision: i64,
    name: String,
    route: chess::Route,
    start_at: usize,
}

// Check the prospective authoring suffix against current learner replies,
// including a conflict at a transposed position with a different route.
pub(crate) fn conflict(
    tx: &Connection,
    input: ConflictInput,
    withheld: &[String],
    stopped: &dyn Fn() -> bool,
) -> Result<ConflictView> {
    input.book.validate()?;
    let route = chess::Route {
        fen: "".into(),
        moves: input.moves,
    };
    if chess::route_crosses_positions(&route, withheld, &|| {
        ensure!(!stopped(), Unavailable);
        Ok(())
    })? {
        return Ok(ConflictView::Withheld);
    }
    let revision = catalog::game_review_revision(tx, &input.book.id, &input.book.color)?;
    let mut found = None;
    chess::visit_route(&route, |ply, board, movement| {
        use pgn_reader::shakmaty::Position;
        ensure!(!stopped(), Unavailable);
        if found.is_some() || ply < input.start_at || chess::color_name(board.turn()) != input.book.color {
            return Ok(());
        }
        let position = chess::position_id(board);
        let proposed = chess::uci(movement);
        if let Some(saved) =
            catalog::authored_reply_position(tx, &input.book.id, &input.book.color, &position)?
            && saved.movement != proposed
        {
            let card = catalog::opening_card_id(&input.book.id, &position, &saved.version);
            found = Some((ply, position, card, saved.movement, proposed));
        }
        Ok(())
    })?;
    let Some((ply, position, card, saved, proposed)) = found else {
        return Ok(ConflictView::Clear);
    };
    let mut query = tx.prepare_cached(
        "SELECT membership.line,
                CASE WHEN octet_length(o.canonical_route)<=16384
                     THEN o.canonical_route END, o.start_at
         FROM opening_reply_line membership
         CROSS JOIN opening_catalog_head h
         CROSS JOIN opening_catalog_line active
           ON (active.repertoire,active.color,active.generation,active.line) =
              (h.repertoire,h.color,h.generation,membership.line)
         CROSS JOIN openings o ON o.id=active.line
         WHERE membership.card=?1 AND (h.repertoire,h.color)=(?2,?3)
         ORDER BY membership.line LIMIT 65",
    )?;
    let mut rows = query.query((&card, &input.book.id, &input.book.color))?;
    let mut witness = None;
    let mut protected_witness = false;
    for _ in 0..64 {
        let Some(row) = rows.next()? else {
            break;
        };
        ensure!(!stopped(), Unavailable);
        let line_id: String = row.get(0)?;
        let start_at: usize = row.get(2)?;
        let Some(encoded) = row.get::<_, Option<String>>(1)? else {
            continue;
        };
        let Ok(mut route) = serde_json::from_str::<chess::Route>(&encoded) else {
            continue;
        };
        let mut index_of_move = None;
        let mut prefix_withheld = false;
        let visited = chess::visit_route(&route, |index, board, movement| {
            ensure!(!stopped(), Unavailable);
            if index_of_move.is_some() {
                return Ok(());
            }
            let candidate_position = chess::position_id(board);
            prefix_withheld |= withheld.contains(&candidate_position);
            if index >= start_at
                && chess::uci(movement) == saved
                && candidate_position == position
            {
                index_of_move.get_or_insert(index);
            }
            Ok(())
        });
        if visited.is_err() {
            ensure!(!stopped(), Unavailable);
            continue;
        }
        if let Some(ply) = index_of_move {
            if prefix_withheld {
                protected_witness = true;
                continue;
            }
            // The editor only needs the route through the addressed reply.
            // The independently guarded replacement preview owns later moves.
            route.moves.truncate(ply + 1);
            let name = tx
                .query_row(
                    "SELECT name FROM published_opening_payloads WHERE id=?1",
                    [&line_id],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or(Unavailable)?;
            witness = Some(Witness {
                line_id,
                ply,
                revision,
                name,
                route,
                start_at,
            });
            break;
        }
    }
    if witness.is_none() && protected_witness {
        return Ok(ConflictView::Withheld);
    }
    Ok(ConflictView::Conflict {
        ply,
        saved,
        proposed,
        witness,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use serde_json::{Value, json};

    #[test]
    fn published_path_and_conflict_use_only_addressed_openings() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let path = fixture.path().join("browse.sqlite3");
        let writer = Database::init(&path)?;
        let save = |name: &str, moves: &[&str], book: Option<&str>, start_at| {
            catalog::save_opening(
                &writer,
                &catalog::OpeningInput {
                    name: name.into(),
                    color: "white".into(),
                    route: chess::Route {
                        fen: "".into(),
                        moves: moves.iter().map(ToString::to_string).collect(),
                    },
                    start_at,
                },
                book,
            )
        };
        let prefix = ["e2e4", "c7c6", "g1f3", "d7d5", "e4d5", "c6d5", "d2d4"];
        let saved = [&prefix[..], &["b8c6", "f1b5"]].concat();
        let played = [&prefix[..], &["g8f6", "b1c3", "b8c6", "f1b5"]].concat();
        let book = save("Caro-Kann", &saved, None, 0)?;
        let line = &book;
        let dataset = db::dataset(&writer)?;
        let make_input = |moves: &[&str]| -> Result<Input> {
            Ok(serde_json::from_value(json!({
                "dataset": dataset, "book": {"id":book, "color":"white"}, "moves": moves,
            }))?)
        };
        // The mounted Spar picker asks for this projection. Example labels and
        // payloads can be unavailable while membership and next moves still work.
        let restricted = Database::read(&path)?;
        restricted.authorizer(Some(|event: AuthContext<'_>| match event.action {
            AuthAction::Read { table_name: "repertoire_choices", column_name, .. }
                if matches!(column_name, "repertoire_id" | "color") => Authorization::Allow,
            AuthAction::Read { table_name, .. } if matches!(table_name,
                "opening_catalog_head" | "opening_catalog_line" | "opening_line_revision") => Authorization::Allow,
            AuthAction::Select | AuthAction::Function { .. } => Authorization::Allow,
            _ => Authorization::Deny,
        }));
        let mut addressed = make_input(&prefix)?;
        addressed.projection = Some(Projection::Prefix);
        let picked = serde_json::to_value(read(&restricted, addressed, &[], &|| false)?)?;
        assert_eq!(picked["kind"], "prefix");
        assert_eq!(picked["matched"], prefix.len());
        assert_eq!(picked["next"], json!(["b8c6"]));
        assert!(picked["spar_basis"].is_string());
        // The original full-page projection needs the prohibited example data.
        assert!(read(&restricted, make_input(&prefix)?, &[], &|| false).is_err());
        let lookup = |moves: &[&str]| -> Result<Value> {
            let reader = Database::read(&path)?;
            reader.authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Read { table_name, .. }
                    if [
                        "metadata",
                        "repertoire_choices",
                        "opening_catalog_head",
                        "opening_catalog_line",
                        "opening_line_revision",
                        "published_opening_payloads",
                        "openings",
                        "opening_line_label",
                        "opening_catalog_route_label",
                        "opening_catalog_publication",
                    ]
                    .contains(&table_name) =>
                {
                    Authorization::Allow
                }
                AuthAction::Select
                | AuthAction::Function { .. }
                | AuthAction::Transaction { .. } => Authorization::Allow,
                _ => Authorization::Deny,
            }));
            let result = read(&reader, make_input(moves)?, &[], &|| false)?;
            assert_eq!(reader.total_changes(), 0);
            Ok(serde_json::to_value(result)?)
        };
        let departure = lookup(&played)?;
        assert_eq!(departure["books"][0]["matched"], 7);
        assert_eq!(departure["books"][0]["next"], json!(["b8c6"]));
        assert_eq!(departure["books"][0]["lines"][0]["name"], "Caro-Kann");
        let end = lookup(&[&saved[..], &["g8f6"]].concat())?;
        assert_eq!(end["books"][0]["matched"], saved.len());
        assert_eq!(end["books"][0]["next"], json!([]));
        let other_order = [
            "g1f3", "c7c6", "e2e4", "d7d5", "e4d5", "c6d5", "d2d4", "b8c6",
        ];
        assert_eq!(lookup(&other_order)?["books"][0]["matched"], 0);
        let alternative = [&saved[..8], &["c2c4", "g8f6", "b1c3"]].concat();
        let conflict_lookup = || -> Result<Value> {
            let reader = Database::read(&path)?;
            reader.authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Read {
                    table_name: "openings",
                    column_name: "route",
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }));
            let result = conflict(
                &reader,
                serde_json::from_value(json!({
                    "dataset": dataset, "book": {"id":book, "color":"white"},
                    "moves": alternative, "start_at": 8,
                }))?,
                &[],
                &|| false,
            )?;
            assert_eq!(reader.total_changes(), 0);
            Ok(serde_json::to_value(result)?)
        };
        let conflict_result = conflict_lookup()?;
        assert_eq!(conflict_result["saved"], "f1b5");
        assert_eq!(conflict_result["proposed"], "c2c4");
        assert_eq!(conflict_result["witness"]["line_id"], *line);
        assert_eq!(conflict_result["witness"]["ply"], 8);
        save("Caro-Kann after Nf6", &played, Some(&book), 8)?;
        let now_covered = lookup(&played)?;
        assert_eq!(now_covered["books"][0]["matched"], played.len());
        assert_eq!(
            now_covered["books"][0]["lines"][0]["name"],
            "Caro-Kann after Nf6"
        );
        crate::opening_catalog::set_test_canonical_route(&writer, line, None)?;
        let unavailable = lookup(&saved)?;
        assert!(
            unavailable["books"][0]["lines"]
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| entry["id"] != *line)
        );
        for route in [None, Some(r#"{"fen":"invalid","moves":["e2e4"]}"#)] {
            writer.execute(
                "UPDATE openings SET canonical_route=?2 WHERE id=?1",
                (line, route),
            )?;
            let missing_witness = conflict_lookup()?;
            assert_eq!(missing_witness["saved"], "f1b5");
            assert_eq!(missing_witness["proposed"], "c2c4");
            assert!(missing_witness["witness"].is_null());
        }
        Ok(())
    }
}

/// Whether a played opponent move follows a published standard-start prefix.
pub(crate) fn spar_prefix_membership(
    db: &Connection, repertoire: &str, color: &str, route: &chess::Route, ply: usize,
) -> Result<Option<bool>> {
    let book = Address { id: repertoire.into(), color: color.into() };
    book.validate()?;
    if !has_path(db, &book, &route.fen, &path_key(&route.moves[..ply])?)? {
        return Ok(None);
    }
    Ok(Some(has_path(db, &book, &route.fen, &path_key(&route.moves[..=ply])?)?))
}
