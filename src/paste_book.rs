//! Paste review accepts a validated, disposable main line. No archive, grade or
//! attempt is opened here. Study supplies only its current disclosure boundary.
use crate::http_result::{ApiError, ViewResult};
use crate::{
    catalog, chess, db, opening_book, opening_edges, opening_variants,
    optional_read::{self, Reader, Unavailable},
};
use anyhow::{Result, ensure};
use axum::{Json, response::IntoResponse};
use pgn_reader::shakmaty::Position;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    dataset: String,
    color: String,
    fen: String,
    moves: Vec<String>,
    practice: Option<Practice>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Practice {
    revision: String,
    ply: usize,
    // Explicit null means reveal. A missing field is never a reveal.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    movement: Option<String>,
}

#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Covered,
    Gap,
    Miss,
    Unavailable,
    Unsupported,
}

#[derive(Serialize, Debug)]
struct Preview {
    kind: Kind,
    ply: usize,
    answers: Vec<String>,
    revision: String,
}

// Linked lines have no opponent-edge index. Prepare their effective published
// moves once per authoring basis on a separate bounded optional worker. This
// cache contains no game, attempt or disclosure state. It cannot authorize a
// response until the indexed reader checks both clocks in its own snapshot.
#[derive(PartialEq, Eq)]
struct Basis {
    path: PathBuf,
    dataset: String,
    color: String,
    revision: i64,
}

#[derive(Default)]
struct Branches {
    edges: HashMap<String, BTreeSet<String>>,
    replies: HashMap<String, BTreeSet<String>>,
}
type Ready = Arc<(Basis, Branches)>;
static READY: Mutex<Option<Ready>> = Mutex::new(None);

fn prepare(db: &Connection, basis: Basis, stopped: &dyn Fn() -> bool) -> Result<Ready> {
    if let Some(saved) = READY.try_lock().map_err(|_| Unavailable)?.as_ref()
        && saved.0 == basis
    {
        return Ok(saved.clone());
    }
    let mut linked = Branches::default();
    let mut remaining = 64_000usize;
    opening_variants::visit_color_book_routes(db, &basis.color, stopped, |route, start_at| {
        chess::visit_route(&route, |ply, board, mv| {
            ensure!(!stopped() && remaining > 0, Unavailable);
            remaining -= 1;
            let position = chess::position_id(board);
            linked
                .edges
                .entry(position.clone())
                .or_default()
                .insert(chess::uci(mv));
            if ply >= start_at && chess::color_name(board.turn()) == basis.color {
                linked
                    .replies
                    .entry(position)
                    .or_default()
                    .insert(chess::uci(mv));
            }
            Ok(())
        })
    })?;
    ensure!(!stopped(), Unavailable);
    let ready = Arc::new((basis, linked));
    *READY.try_lock().map_err(|_| Unavailable)? = Some(ready.clone());
    Ok(ready)
}

enum Lookup {
    Complete(Preview),
    Cold(Basis, Input),
}

fn snapshot(
    db: &Connection,
    path: PathBuf,
    input: Input,
    prepared: Option<Ready>,
    stopped: &dyn Fn() -> bool,
) -> Result<Lookup> {
    ensure!(
        matches!(input.color.as_str(), "white" | "black")
            && input.fen.len() <= 256
            && (1..=chess::MAX_PLIES).contains(&input.moves.len()),
        "Invalid game"
    );
    ensure!(db::dataset(db)? == input.dataset, "Tempo library changed");
    let revision = opening_book::game_revision(db)?;
    // opening_edges indexes only canonical standard-start routes.
    if chess::fen(&chess::position(&input.fen)?) != chess::fen(&chess::position("")?) {
        return Ok(Lookup::Complete(Preview {
            kind: Kind::Unsupported,
            ply: 0,
            answers: Vec::new(),
            revision: revision.to_string(),
        }));
    }
    let basis = Basis {
        path,
        dataset: input.dataset.clone(),
        color: input.color.clone(),
        revision,
    };
    let cached = match prepared {
        Some(ready) => {
            ensure!(ready.0 == basis, Unavailable);
            Some(ready)
        }
        None => READY
            .try_lock()
            .map_err(|_| Unavailable)?
            .as_ref()
            .filter(|r| r.0 == basis)
            .cloned(),
    };
    let empty = Branches::default();
    let branches = if let Some(ready) = &cached {
        &ready.1
    } else {
        // Ordinary books need only the indexed lane, even under optional load.
        let ids = catalog::repertoire_ids_for_color(db, &input.color)?;
        ensure!(ids.len() <= catalog::REPERTOIRE_PAGE, Unavailable);
        for id in ids {
            ensure!(!stopped(), Unavailable);
            if opening_variants::has_unlisted_coverage_variant(db, &id, &input.color, 0)? {
                return Ok(Lookup::Cold(basis, input));
            }
        }
        &empty
    };
    let withheld = crate::study_disclosure::withheld_opening_positions(db)?;
    Ok(Lookup::Complete(compare(
        db, input, revision, branches, &withheld, stopped,
    )?))
}

#[cfg(test)]
thread_local! {
    pub(super) static DISPATCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) async fn read(path: PathBuf, input: Input, received_at: Instant) -> ViewResult {
    read_with_clock(path, input, received_at, |_| Instant::now()).await
}

async fn read_with_clock(
    path: PathBuf,
    input: Input,
    received_at: Instant,
    delivered_at: impl Fn(Reader) -> Instant,
) -> ViewResult {
    let (view, until) = resolve(path, input, received_at, delivered_at).await?;
    let response = Json(view).into_response();
    if Instant::now() >= until {
        return Err(ApiError(Unavailable.into()));
    }
    Ok(response)
}

pub(crate) async fn departure(
    path: PathBuf,
    dataset: String,
    color: String,
    fen: String,
    moves: Vec<String>,
    start: Instant,
) -> Result<(String, usize, String), ApiError> {
    let (view, _) = resolve(
        path,
        Input {
            dataset,
            color,
            fen,
            moves,
            practice: None,
        },
        start,
        |_| Instant::now(),
    )
    .await?;
    let kind = match view.kind {
        Kind::Miss => "miss",
        Kind::Gap => "gap",
        Kind::Covered => "covered",
        _ => return Err(ApiError(Unavailable.into())),
    };
    Ok((kind.into(), view.ply, view.revision))
}

async fn resolve(
    path: PathBuf,
    mut input: Input,
    received_at: Instant,
    delivered_at: impl Fn(Reader) -> Instant,
) -> Result<(Preview, Instant), ApiError> {
    #[cfg(test)]
    DISPATCHES.set(DISPATCHES.get() + 1);
    let deadline = received_at + Duration::from_secs(4);
    let mut prepared = None;
    // At most one cold preparation and one fresh lookup. Any revision race
    // fails closed instead of serving obsolete replies or spinning.
    loop {
        let until = deadline.min(Reader::PastePreview.deadline());
        if Instant::now() >= until {
            return Err(ApiError(Unavailable.into()));
        }
        let database = path.clone();
        let lookup = optional_read::project_before(
            Reader::PastePreview,
            path.clone(),
            until,
            optional_read::VM_BUDGET,
            move |db, stopped| {
                let tx = db.transaction()?;
                snapshot(&tx, database, input, prepared, stopped)
            },
            |view, _, _| Ok(view),
        )
        .await;
        // A completed worker error can be buffered past the same cutoff as a value.
        if delivered_at(Reader::PastePreview) >= until {
            return Err(ApiError(Unavailable.into()));
        }
        let (basis, game) = match lookup.map_err(ApiError)? {
            Lookup::Complete(view) => {
                if Instant::now() >= until {
                    return Err(ApiError(Unavailable.into()));
                }
                return Ok((view, until));
            }
            Lookup::Cold(basis, game) => (basis, game),
        };
        input = game;
        let ready = optional_read::project_before(
            Reader::PasteBranches,
            path.clone(),
            deadline,
            optional_read::VM_BUDGET,
            move |db, stopped| {
                let tx = db.transaction()?;
                ensure!(
                    db::dataset(&tx)? == basis.dataset
                        && opening_book::game_revision(&tx)? == basis.revision,
                    Unavailable
                );
                prepare(&tx, basis, stopped)
            },
            |ready, _, _| Ok(ready),
        )
        .await;
        if delivered_at(Reader::PasteBranches) >= deadline {
            return Err(ApiError(Unavailable.into()));
        }
        prepared = Some(ready.map_err(ApiError)?);
    }
}

fn compare(
    db: &Connection,
    input: Input,
    revision: i64,
    linked: &Branches,
    withheld: &[String],
    stopped: &dyn Fn() -> bool,
) -> Result<Preview> {
    let color = match input.color.as_str() {
        "white" => "white",
        "black" => "black",
        _ => anyhow::bail!("Choose White or Black."),
    };
    ensure!(
        input.fen.len() <= 256 && !input.moves.is_empty(),
        "Invalid game"
    );
    let route = chess::Route {
        fen: input.fen,
        moves: input.moves,
    };
    let books = catalog::repertoire_ids_for_color(db, color)?;
    ensure!(books.len() <= catalog::REPERTOIRE_PAGE, Unavailable);
    let mut result = Preview {
        kind: Kind::Covered,
        ply: route.moves.len(),
        answers: vec![],
        revision: revision.to_string(),
    };
    // Continue validating the tail after the first departure. No further book
    // reads or alternative answers are allowed after this stop.
    chess::visit_route(&route, |ply, board, mv| {
        ensure!(!stopped(), Unavailable);
        let played = chess::uci(mv);
        ensure!(played == route.moves[ply], "Expected canonical moves");
        if result.kind != Kind::Covered {
            return Ok(());
        }
        let position = chess::position_id(board);
        if withheld.contains(&position) {
            result.kind = Kind::Unavailable;
            result.ply = 0;
            return Ok(());
        }
        let branches = linked.edges.get(&position);
        if branches.is_some_and(|moves| moves.contains(&played)) {
            return Ok(());
        }
        let has = |id: &str, movement: Option<&str>| -> Result<bool> {
            ensure!(!stopped(), Unavailable);
            Ok(!opening_edges::support(db, id, color, &position, movement, 1)?.is_empty())
        };
        for id in &books {
            if has(id, Some(&played))? {
                return Ok(());
            }
        }
        result.ply = ply;
        result.kind = Kind::Gap;
        if chess::color_name(board.turn()) != color {
            return Ok(());
        }
        let mut answers = linked.replies.get(&position).cloned().unwrap_or_default();
        let mut ungraded = Vec::new();
        for id in &books {
            if !has(id, None)? {
                continue;
            }
            if let Some(reply) = catalog::coverage_reply_move(db, id, color, &position)? {
                ensure!(has(id, Some(&reply))?, Unavailable);
                chess::parse_move(board, &reply)?;
                answers.insert(reply);
            } else {
                ungraded.push(id);
            }
        }
        if answers.is_empty() {
            // Distinguish a terminal marker from setup-only support only if
            // no independent repertoire supplies a published reply.
            if branches.is_some() {
                result.kind = Kind::Unavailable;
                return Ok(());
            }
            let moves = chess::legal(board);
            for id in ungraded {
                for legal in &moves {
                    if has(id, Some(legal))? {
                        result.kind = Kind::Unavailable;
                        return Ok(());
                    }
                }
            }
        } else {
            result.kind = Kind::Miss;
            result.answers = answers.into_iter().collect();
        }
        Ok(())
    })?;
    match input.practice {
        None => result.answers.clear(),
        Some(practice)
            if practice.revision != result.revision
                || practice.ply != result.ply
                || result.kind != Kind::Miss =>
        {
            result.kind = Kind::Unavailable;
            result.answers.clear();
            result.ply = 0;
        }
        Some(practice) => {
            if let Some(attempt) = practice.movement
                && !result.answers.contains(&attempt)
            {
                result.answers.clear();
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    fn input(db: &Connection, color: &str, pgn: &str) -> Result<Input> {
        let route = chess::parse_gap_pgn(pgn)?.main;
        Ok(Input {
            dataset: db::dataset(db)?,
            color: color.into(),
            fen: route.fen,
            moves: route.moves,
            practice: None,
        })
    }

    fn save(
        db: &Connection,
        color: &str,
        name: &str,
        pgn: &str,
        book: Option<&str>,
    ) -> Result<String> {
        catalog::save_opening(
            db,
            &catalog::OpeningInput {
                name: name.into(),
                color: color.into(),
                route: chess::parse_gap_pgn(pgn)?.main,
                start_at: 0,
            },
            book,
        )
    }

    #[test]
    fn indexed_first_departure_never_grades_or_hydrates_unrelated_content() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("preview.sqlite");
        let db = Database::init(&path)?;
        let base = save(
            &db,
            "white",
            "Indian",
            "1. d4 Nf6 2. c4 g6 3. Nc3 Bg7 4. e4",
            None,
        )?;
        save(
            &db,
            "white",
            "Transposition",
            "1. d4 g6 2. c4 Nf6 3. Nc3",
            Some(&base),
        )?;
        let lookup = |pgn: &str, withheld: &[String], poison: bool| -> Result<Preview> {
            let game = input(&db, "white", pgn)?;
            let reader = Database::read(&path)?;
            reader.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
                AuthAction::Read {
                    table_name:
                        "repertoire_choices"
                        | "opening_catalog_head"
                        | "opening_catalog_line"
                        | "opening_line_edge"
                        | "opening_catalog_reply"
                        | "cards"
                        | "active_opening_position",
                    ..
                }
                | AuthAction::Function { .. }
                | AuthAction::Select => Authorization::Allow,
                _ => Authorization::Deny,
            }));
            reader.progress_handler(100_000, Some(|| true));
            if poison {
                reader.prepare("SELECT route FROM openings")?;
            }
            let view = compare(&reader, game, 1, &Branches::default(), withheld, &|| false)?;
            assert_eq!(reader.total_changes(), 0);
            Ok(view)
        };
        let setup = catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Setup".into(),
                color: "white".into(),
                route: chess::parse_gap_pgn("1. e4 e5 2. Nf3")?.main,
                start_at: 2,
            },
            None,
        )?;
        // The old early return would veto the independent d4 reply.
        let root = chess::position_id(&chess::position("")?);
        assert!(catalog::coverage_reply_move(&db, &setup, "white", &root)?.is_none());
        assert!(!opening_edges::support(&db, &setup, "white", &root, Some("e2e4"), 1)?.is_empty());
        assert_eq!(lookup("1. c4", &[], false)?.kind, Kind::Miss);
        let mut game = input(&db, "white", "1. c4")?;
        game.practice = Some(Practice {
            revision: lookup("1. c4", &[], false)?.revision,
            ply: 0,
            movement: None,
        });
        let shown = compare(&db, game, 1, &Branches::default(), &[], &|| false)?;
        assert_eq!(shown.answers, ["d2d4"]);
        let transposed = "1. d4 g6 2. c4 Nf6 3. Nc3 Bg7 4. e4";
        assert!(lookup(transposed, &[], true).is_err());
        assert_eq!(lookup(transposed, &[], false)?.kind, Kind::Covered);
        let miss = lookup("1. d4 g6 2. c4 Nf6 3. Nc3 Bg7 4. Nf3 d6", &[], false)?;
        assert_eq!(
            (miss.kind, miss.ply, miss.answers),
            (Kind::Miss, 6, Vec::<String>::new())
        );
        for (pgn, ply) in [
            ("1. d4 d5 2. c4", 1),
            ("1. d4 Nf6 2. c4 g6 3. Nc3 Bg7 4. e4 d6", 7),
        ] {
            let gap = lookup(pgn, &[], false)?;
            assert_eq!((gap.kind, gap.ply), (Kind::Gap, ply));
        }
        let hidden = lookup("1. e4", &[chess::position_id(&chess::position("")?)], false)?;
        assert_eq!(hidden.kind, Kind::Unavailable);
        assert!(hidden.answers.is_empty());
        Ok(())
    }

    fn cold_rejoin_uses_position_edges_without_named_witnesses() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rejoin.sqlite");
        let db = Database::init(&path)?;
        let base = save(&db, "white", "Knight", "1. Nf3 d5 2. g3", None)?;
        save(
            &db,
            "white",
            "Retained",
            "1. Nf3 Nf6 2. d4 d5 3. g3 e6 4. Bg2",
            Some(&base),
        )?;
        db.execute(
            "INSERT INTO opening_variant(id,base,color,name) VALUES('rejoin',?1,'white','Rejoin')",
            [&base],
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
        let restricted = || -> Result<Connection> {
            let reader = Database::read(&path)?;
            reader.authorizer(Some(|event: AuthContext<'_>| match event.action {
                AuthAction::Read {
                    table_name: "openings",
                    column_name: "start_at",
                    ..
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }));
            Ok(reader)
        };
        // The path visitor needs the inherited witness on this exact rejoin.
        let original =
            opening_variants::visit_book_routes(&restricted()?, &|| false, |_, _, _, _| Ok(()))
                .unwrap_err();
        assert!(
            original.to_string().contains("openings.start_at"),
            "{original:#}"
        );
        let reader = restricted()?;
        let game = input(&db, "white", "1. Nf3 d5 2. d4 Nf6 3. g3 e6 4. Bg2")?;
        let Lookup::Cold(basis, game) = snapshot(&reader, path.clone(), game, None, &|| false)?
        else {
            panic!("expected cold preparation")
        };
        let ready = prepare(&reader, basis, &|| false)?;
        let Lookup::Complete(view) = snapshot(&reader, path, game, Some(ready), &|| false)? else {
            panic!("expected prepared result")
        };
        assert_eq!(view.kind, Kind::Covered);
        Ok(())
    }

    #[tokio::test]
    async fn linked_choices_and_revision_through_real_read() -> Result<()> {
        // Serialize cold fixtures that exercise the single prepared-book cache.
        cold_rejoin_uses_position_edges_without_named_witnesses()?;
        use axum::body::to_bytes;
        use serde_json::{Value, json};
        let dir = tempfile::tempdir()?;
        let setup_path = dir.path().join("setup.sqlite");
        let setup_db = Database::init(&setup_path)?;
        let base = catalog::save_opening(
            &setup_db,
            &catalog::OpeningInput {
                name: "Approach".into(),
                color: "white".into(),
                route: chess::parse_gap_pgn("1. e4 e5 2. Nf3")?.main,
                start_at: 2,
            },
            None,
        )?;
        save(&setup_db, "white", "Independent", "1. d4", None)?;
        let preview = |pgn: &str, practice: Option<Practice>| {
            let game = input(&setup_db, "white", pgn);
            let path = setup_path.clone();
            async move {
                let mut game = game?;
                game.practice = practice;
                let response = read(path, game, Instant::now())
                    .await
                    .map_err(|err| err.0)?;
                Ok::<Value, anyhow::Error>(serde_json::from_slice(
                    &to_bytes(response.into_body(), 16_384).await?,
                )?)
            }
        };
        for linked in [false, true] {
            if linked {
                setup_db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES('bishop',?1,'white','Bishop')",[&base])?;
                opening_variants::insert_line(
                    &setup_db,
                    "bishop",
                    &opening_variants::Line {
                        route: chess::parse_gap_pgn("1. e4 e5 2. Bc4")?.main,
                        start_at: 2,
                        replaces: true,
                    },
                )?;
            }
            let miss = preview("1. c4", None).await?;
            assert_eq!(miss["kind"], "miss");
            for movement in [None, Some("e2e4")] {
                let shown = preview(
                    "1. c4",
                    Some(Practice {
                        revision: miss["revision"].as_str().unwrap().into(),
                        ply: 0,
                        movement: movement.map(str::to_owned),
                    }),
                )
                .await?;
                assert_eq!(
                    shown["answers"],
                    if movement.is_none() {
                        json!(["d2d4"])
                    } else {
                        json!([])
                    }
                );
            }
            if linked {
                // Negative control: treating the setup edge as a reply
                // would accept e4 in the very same consumer.
                let mut bad = Branches::default();
                let root = chess::position_id(&chess::position("")?);
                bad.replies.entry(root).or_default().insert("e2e4".into());
                let mut probe = input(&setup_db, "white", "1. c4")?;
                probe.practice = Some(Practice {
                    revision: miss["revision"].as_str().unwrap().into(),
                    ply: 0,
                    movement: Some("e2e4".into()),
                });
                let leaked = compare(
                    &setup_db,
                    probe,
                    opening_book::game_revision(&setup_db)?,
                    &bad,
                    &[],
                    &|| false,
                )?;
                assert!(leaked.answers.contains(&"e2e4".to_owned()));
            }
            let bishop = preview("1. e4 e5 2. Bc4", None).await?;
            assert_eq!(bishop["kind"], if linked { "covered" } else { "miss" });
            if !linked {
                assert_eq!(bishop["ply"], 2);
            }
        }
        let path = dir.path().join("linked.sqlite");
        let db = Database::init(&path)?;
        let base = save(&db, "black", "Sicilian", "1. e4 c5", None)?;
        let request = |pgn: &str, practice: Option<Practice>| {
            let path = path.clone();
            let game = input(&db, "black", pgn);
            async move {
                let mut game = game?;
                game.practice = practice;
                let response = read(path, game, Instant::now())
                    .await
                    .map_err(|error| error.0)?;
                let bytes = to_bytes(response.into_body(), 16_384).await?;
                Ok::<Value, anyhow::Error>(serde_json::from_slice(&bytes)?)
            }
        };
        let lookup = |pgn: &str| request(pgn, None);
        let held = Reader::PasteBranches.slot().try_acquire()?;
        let first = lookup("1. e4 e5").await?;
        drop(held);
        assert_eq!(first["answers"], json!([]));
        assert_eq!(first["kind"], "miss");
        db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES('linked',?1,'black','Classical')",[&base])?;
        opening_variants::insert_line(
            &db,
            "linked",
            &opening_variants::Line {
                route: chess::parse_gap_pgn("1. e4 e5")?.main,
                start_at: 1,
                replaces: true,
            },
        )?;
        let next = lookup("1. e4 e5").await?;
        assert_ne!(first["revision"], next["revision"]);
        assert_eq!(next["kind"], "covered");
        let _busy = Reader::PasteBranches.slot().try_acquire()?;
        let alternatives = lookup("1. e4 c6").await?;
        assert_eq!(alternatives["answers"], json!([]));
        let practice = |basis: &Value, ply: usize, movement: Option<&str>| {
            request(
                "1. e4 c6",
                Some(Practice {
                    revision: basis["revision"].as_str().unwrap().into(),
                    ply,
                    movement: movement.map(str::to_owned),
                }),
            )
        };
        let wrong = practice(&alternatives, 1, Some("c7c6")).await?;
        assert_eq!(wrong["kind"], "miss");
        assert_eq!(wrong["answers"], json!([]));
        for movement in [Some("e7e5"), Some("c7c5"), None] {
            let shown = practice(&alternatives, 1, movement).await?;
            assert_eq!(shown["answers"], json!(["c7c5", "e7e5"]));
        }
        for (basis, ply) in [(&first, 1), (&alternatives, 0)] {
            let stale = practice(basis, ply, None).await?;
            assert_eq!(stale["kind"], "unavailable");
            assert_eq!(stale["answers"], json!([]));
        }
        assert!(serde_json::from_value::<Practice>(json!({"revision":"1","ply":1})).is_err());
        assert!(
            serde_json::from_value::<Practice>(json!({"revision":"1","ply":1,"movement":null}))
                .is_ok()
        );
        let gap = lookup("1. e4 c5 2. Nf3").await?;
        assert_eq!(gap["kind"], "gap");
        assert_eq!(gap["ply"], 2);
        drop(_busy);

        // A cold White lookup must never decode a Black route. The original
        // all-color visitor is the controlled negative against this poison.
        let white = save(&db, "white", "King pawn", "1. e4", None)?;
        db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES('white-alt',?1,'white','Queen pawn')",[&white])?;
        opening_variants::insert_line(
            &db,
            "white-alt",
            &opening_variants::Line {
                route: chess::parse_gap_pgn("1. d4")?.main,
                start_at: 0,
                replaces: true,
            },
        )?;
        assert_eq!(
            db.execute(
                "UPDATE opening_variant_line SET route='!' WHERE variant='linked'",
                []
            )?,
            1
        );
        assert!(opening_variants::visit_book_routes(&db, &|| false, |_, _, _, _| Ok(())).is_err());
        let expired = read(
            path.clone(),
            input(&db, "white", "1. d4")?,
            Instant::now() - Duration::from_secs(4),
        )
        .await;
        assert!(matches!(expired, Err(ApiError(error)) if error.is::<Unavailable>()));
        let response = read(path.clone(), input(&db, "white", "1. d4")?, Instant::now())
            .await
            .map_err(|err| err.0)?;
        let view: Value = serde_json::from_slice(&to_bytes(response.into_body(), 16_384).await?)?;
        assert_eq!(view["kind"], "covered");
        // An equally fresh Black lookup must not reuse White's projection.
        let poison = lookup("1. e4 e5").await.unwrap_err();
        assert!(!poison.is::<Unavailable>(), "{poison:#}");
        // Deliver real failures from each worker at the original cutoff.
        let mut changed = input(&db, "white", "1. d4")?;
        changed.dataset.push('x');
        let timely = read(path.clone(), changed, Instant::now())
            .await
            .unwrap_err();
        assert_eq!(timely.0.to_string(), "Tempo library changed");
        let mut changed = input(&db, "white", "1. d4")?;
        changed.dataset.push('x');
        let start = Instant::now();
        let cutoff = start + Duration::from_secs(4);
        let lookup_error = read_with_clock(path.clone(), changed, start, |_| cutoff)
            .await
            .unwrap_err();
        let preparation_error = read_with_clock(
            path.clone(),
            input(&db, "black", "1. e4 e5")?,
            start,
            |reader| {
                if matches!(reader, Reader::PasteBranches) {
                    cutoff
                } else {
                    start
                }
            },
        )
        .await
        .unwrap_err();
        assert_eq!(
            [
                lookup_error.0.is::<Unavailable>(),
                preparation_error.0.is::<Unavailable>()
            ],
            [true, true],
            "late lookup and preparation errors must be unavailable"
        );
        let mut custom = input(&db, "white", "1. e4 e5 2. Nf3")?;
        custom.fen = chess::fen(&chess::board_at(
            &chess::parse_gap_pgn("1. e4 e5")?.main,
            2,
        )?);
        custom.moves.drain(..2);
        let response = read(path.clone(), custom, Instant::now())
            .await
            .map_err(|err| err.0)?;
        let view: Value = serde_json::from_slice(&to_bytes(response.into_body(), 16_384).await?)?;
        assert_eq!(view["kind"], "unsupported");
        Ok(())
    }
}
