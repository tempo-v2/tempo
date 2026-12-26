//! Published standard-start continuations by chess position or exact Spar prefix.
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::{catalog, chess, db, optional_read::Unavailable};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    dataset: String,
    projection: Option<Projection>,
    moves: Vec<String>,
    book: Option<Address>,
    after: Option<Address>,
    disclosure_basis: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Projection {
    Position,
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

#[derive(Serialize)]
pub(crate) struct Book {
    #[serde(flatten)]
    position: Option<AtPosition>,
    repertoire: catalog::Repertoire,
    matched: Option<usize>,
    next: Vec<String>,
    revision: Option<i64>,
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

#[derive(Serialize)]
struct AtPosition {
    in_book: bool,
    saved_last: bool,
    covered: usize,
    departure_next: Vec<String>,
}

fn position_book(
    tx: &Connection,
    address: &Address,
    route: &chess::Route,
    matched: Option<usize>,
    withheld: bool,
    stopped: &dyn Fn() -> bool,
) -> Result<(AtPosition, Vec<String>)> {
    let mut facts = AtPosition {
        in_book: false,
        saved_last: false,
        covered: matched.unwrap_or_default(),
        departure_next: Vec::new(),
    };
    if withheld { return Ok((facts, Vec::new())); }
    let contains = |position: &str, movement: Option<&str>| -> Result<bool> {
        ensure!(!stopped(), Unavailable);
        Ok(!crate::opening_edges::support(tx,&address.id,&address.color,position,movement,1)?.is_empty())
    };
    let choices = |board: &pgn_reader::shakmaty::Chess| -> Result<Vec<String>> {
        ensure!(!stopped(), Unavailable);
        let position = chess::position_id(board);
        let mut choices = Vec::new();
        for movement in chess::legal(board) {
            if contains(&position, Some(&movement))? {
                choices.push(movement);
            }
        }
        Ok(choices)
    };
    // Exact membership proves all earlier edges in one prefix lookup.
    // On transposition, test only the remaining played edges and the last
    // edge, which can be saved even following a manual departure.
    let end = route.moves.len();
    if matched == Some(end) {
        facts.saved_last = end != 0;
    } else {
        chess::visit_route(route, |ply, board, _| {
            if ply == facts.covered || ply + 1 == end {
                let saved = contains(&chess::position_id(board), Some(&route.moves[ply]))?;
                if ply + 1 == end { facts.saved_last = saved; }
                if ply == facts.covered {
                    if saved { facts.covered += 1; }
                    else { facts.departure_next = choices(board)?; }
                }
            }
            Ok(())
        })?;
    }
    let board = chess::board_at(route, end)?;
    facts.in_book = contains(&chess::position_id(&board), None)?;
    let next = if facts.in_book { choices(&board)? } else { Vec::new() };
    Ok((facts, next))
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
    let disclosure_basis = crate::opening_disclosure::basis(withheld);
    if input.after.is_some()
        && input.disclosure_basis.as_deref() != Some(disclosure_basis.as_str())
    {
        return Ok(View::Changed);
    }
    if input.projection.is_some() {
        ensure!(input.book.is_some() && input.after.is_none()
            && (matches!(input.projection, Some(Projection::Position)) || input.moves.len() <= 64), "Invalid prefix request");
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
        let mut revision = None;
        let mut position = None;
        if selected {
            let (facts, choices) = position_book(tx, &address, &route, matched, replies_withheld, stopped)?;
            position = Some(facts);
            next = choices;
            revision = Some(catalog::game_review_revision(tx, &address.id, &address.color)?);
        }
        books.push(Book {
            position,
            repertoire,
            matched,
            next,
            revision,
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
    fn position_projection_unites_transpositions_without_payloads() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let path = fixture.path().join("positions.sqlite3");
        let writer = Database::init(&path)?;
        let save = |moves: &[&str], book: Option<&str>| {
            catalog::save_opening(
                &writer,
                &catalog::OpeningInput {
                    name: "Gap continuation".into(),
                    color: "white".into(),
                    route: chess::Route {
                        fen: "".into(),
                        moves: moves.iter().map(ToString::to_string).collect(),
                    },
                    start_at: 0,
                },
                book,
            )
        };
        let path_a = ["d2d4","g8f6","c2c4","g7g6","b1c3"];
        let path_b = ["d2d4","g7g6","c2c4","g8f6","b1c3"];
        let book = save(&[&path_a[..], &["f8g7"]].concat(), None)?;
        let dataset = db::dataset(&writer)?;
        let lookup = |moves: &[&str], withheld: &[String], position: bool| -> Result<Value> {
            let reader = Database::read(&path)?;
            reader.authorizer(Some(|event: AuthContext<'_>| match event.action {
                AuthAction::Read { table_name, .. } if matches!(table_name,
                    "repertoire_choices" | "opening_catalog_head" | "opening_catalog_line"
                    | "opening_line_edge" | "opening_line_revision") => Authorization::Allow,
                AuthAction::Select | AuthAction::Function { .. } => Authorization::Allow,
                _ => Authorization::Deny,
            }));
            reader.progress_handler(20_000, Some(|| true));
            let mut input: Input = serde_json::from_value(json!({
                "dataset": dataset,"book": {"id":book,"color":"white"},"moves":moves,
            }))?;
            if position { input.projection = Some(Projection::Position); }
            else {
                // Controlled negative probe of the removed line hydration.
                reader.prepare("SELECT name,start_at FROM published_opening_payloads WHERE id=?1")?;
            }
            Ok(serde_json::to_value(read(&reader, input, withheld, &|| false)?)?)
        };
        // Negative control: the former complete-lines consumer needs forbidden payloads.
        assert!(lookup(&path_a, &[], false).is_err());
        assert_eq!(lookup(&path_a, &[], true)?["books"][0]["next"], json!(["f8g7"]));
        // Unpublished support must not consume the visible query's SQL budget.
        writer.execute("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<125000)
          INSERT INTO opening_line_edge SELECT repertoire,color,position,movement,'!'||printf('%07d',i)||'a',ply,generation+1
          FROM opening_line_edge,n WHERE line=?1 AND ply=5", [&book])?;
        // Grow the other side too, with active unrelated canonical routes.
        writer.execute("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<20000)
          INSERT INTO openings(id,repertoire_id,name,color,route,start_at,archived)
          SELECT '!'||printf('%07d',i)||'b',?1,'Other','white','{}',0,1 FROM n", [&book])?;
        writer.execute("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<20000)
          INSERT INTO opening_catalog_line SELECT repertoire,color,generation,'!'||printf('%07d',i)||'b',drill_root,json_array('e2e4')
          FROM opening_catalog_line,n WHERE line=?1", [&book])?;
        assert_eq!(lookup(&path_a, &[], true)?["books"][0]["next"], json!(["f8g7"]));
        // Lose a full set of staging turns in the current generation. A
        // repeated position may occupy many plies but only one ID per draft.
        let (at, movement):(String,String)=writer.query_row(
            "SELECT position,movement FROM opening_line_edge WHERE line=?1 AND ply=5",
            [&book], |row|Ok((row.get(0)?,row.get(1)?)))?;
        for i in 0..64 {
            let line=format!("!{i:07}c");
            assert!(crate::opening_edges::reserve(&writer, &book, "white", &line)?);
            for start in [0, 120, 240] {
                crate::opening_edges::write(&writer,&book,"white",&line,
                    &vec![(at.clone(),movement.clone());120],start)?;
            }
        }
        assert!(!crate::opening_edges::reserve(&writer, &book, "white", "overflow")?);
        assert_eq!(lookup(&path_a,&[],true)?["books"][0]["next"], json!(["f8g7"]));
        writer.execute("UPDATE opening_edge_pending SET expires=0",[])?;
        for _ in 0..192 {
            if !crate::opening_edges::expired(&writer)? {break;}
            let before=writer.total_changes();
            crate::opening_edges::reclaim(&writer)?;
            assert!(writer.total_changes()-before<=127);
        }
        assert!(!crate::opening_edges::expired(&writer)?);
        assert_eq!(lookup(&path_a,&[],true)?["books"][0]["next"], json!(["f8g7"]));
        let sibling = save(&[&path_b[..], &["d7d5"]].concat(), Some(&book))?;
        let result = lookup(&path_a, &[], true)?;
        let facts = &result["books"][0];
        let mut next: Vec<String> = serde_json::from_value(facts["next"].clone())?;
        next.sort();
        assert_eq!(next, ["d7d5", "f8g7"]);
        assert!(facts.get("lines").is_none());
        let via = [&path_a[..], &["d7d5"]].concat();
        let result = lookup(&via, &[], true)?;
        assert_eq!(result["books"][0]["matched"], 5);
        assert_eq!(result["books"][0]["covered"], 6);
        assert_eq!(result["books"][0]["saved_last"], true);
        let result = lookup(&via, &[chess::position_id(&chess::position("")?)], true)?;
        assert_eq!(result["replies_withheld"], true);
        assert_eq!(result["books"][0]["next"], json!([]));
        assert_eq!(result["books"][0]["saved_last"], false);
        writer.execute("UPDATE openings SET archived=1 WHERE id=?1", [&sibling])?;
        assert_eq!(lookup(&path_a, &[], true)?["books"][0]["next"], json!(["f8g7"]));
        Ok(())
    }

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
        // The selected book projection needs metadata and indexed position edges.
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
                        "opening_line_edge",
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
        assert_eq!(departure["books"][0]["departure_next"], json!(["b8c6"]));
        assert!(departure["books"][0].get("lines").is_none());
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
        assert_eq!(now_covered["books"][0]["saved_last"], true);
        crate::opening_catalog::set_test_canonical_route(&writer, line, None)?;
        let unavailable = lookup(&saved)?;
        assert_eq!(unavailable["books"][0]["saved_last"], false);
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
