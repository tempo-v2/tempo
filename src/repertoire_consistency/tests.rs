use super::*;
use crate::db::Database;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

fn opening(db: &Connection, name: &str, pgn: &str, destination: Option<&str>) -> Result<String> {
    let input = catalog::OpeningInput {
        name: name.into(),
        color: "white".into(),
        route: chess::parse_gap_pgn(pgn)?.main,
        start_at: 0,
    };
    catalog::save_opening(db, &input, destination)
}

fn request(db: &Connection, repertoire: String) -> Result<ScanRequest> {
    Ok(ScanRequest {
        selection: Selection {
            dataset: db::dataset(db)?,
            repertoire,
            color: "white".into(),
        },
        after: None,
    })
}

#[test]
fn scan_reads_only_authored_scope_and_versions() -> Result<()> {
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("fixture.sqlite");
    let db = Database::init(&path)?;
    let repertoire = opening(&db, "First", "1. Nf3 Nc6 2. e4 e5 *", None)?;
    let scan = request(&db, repertoire.clone())?;
    let second = request(&db, repertoire.clone())?;
    let mut read = Database::read(&path)?;
    read.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::Read {
            table_name: "metadata",
            column_name: "dataset",
        }
        | AuthAction::Read {
            table_name: "repertoire_choices",
            column_name: "repertoire_id" | "color",
        }
        | AuthAction::Read {
            table_name: "coverage_revision" | "opening_line_revision",
            column_name: "repertoire" | "revision",
        }
        | AuthAction::Read {
            table_name: "cards",
            column_name:
                "id" | "kind" | "repertoire_id" | "color" | "position_id" | "quarantined" | "fen"
                | "answers" | "answer_version",
        }
        | AuthAction::Read {
            table_name: "current_opening_catalog_reply",
            column_name: "card",
        }
        | AuthAction::Read {
            table_name: "opening_catalog_head",
            column_name: "repertoire" | "color" | "generation",
        }
        | AuthAction::Read {
            table_name: "opening_catalog_reply",
            column_name: "repertoire" | "color" | "generation" | "card" | "quarantined" | "epoch",
        }
        | AuthAction::Select
        | AuthAction::Transaction { .. }
        | AuthAction::Function { .. } => Authorization::Allow,
        _ => Authorization::Deny,
    }));
    let wanted = |pair: &&Pair| {
        pair.replies
            .iter()
            .map(|reply| reply.san.as_str())
            .collect::<std::collections::BTreeSet<_>>()
            == ["d4", "e4"].into_iter().collect()
    };
    assert!(
        scan_repertoire(&mut read, scan, &|| false)?
            .pairs
            .iter()
            .all(|pair| !wanted(&pair))
    );
    opening(
        &db,
        "Variation",
        "1. Nf3 Nf6 2. d4 e5 3. dxe5 *",
        Some(&repertoire),
    )?;
    opening(
        &db,
        "Another route",
        "1. Nf3 Nf6 2. d4 g6 3. c4 *",
        Some(&repertoire),
    )?;
    let expected = scan_repertoire(&mut read, second, &|| false)?;
    assert_eq!(expected.pairs.iter().filter(wanted).count(), 1);
    assert_eq!(expected.pairs.iter().find(wanted).unwrap().distance, 4);

    let other = opening(&db, "Other book", "1. e4 e5 2. Nf3 Nc6 3. Bc4 *", None)?;
    db.execute("INSERT INTO learning SELECT id,1,2,3,4 FROM cards WHERE repertoire_id=?1 AND kind='opening'", [other])?;
    let after = scan_repertoire(&mut read, request(&db, repertoire)?, &|| false)?;
    assert_eq!(
        serde_json::to_value(expected)?,
        serde_json::to_value(after)?
    );
    assert_eq!(read.total_changes(), 0);
    Ok(())
}

#[test]
fn refuses_edits_that_remove_the_reply_being_kept() -> Result<()> {
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("fixture.sqlite");
    let mut db = Database::init(&path)?;
    let repertoire = opening(&db, "Sole route", "1. Nf3 Nf6 2. Ng1 Nc6 3. e4 *", None)?;
    let scan = request(&db, repertoire)?;
    let report = scan_repertoire(&mut db, scan, &|| false)?;
    let pair = report
        .pairs
        .into_iter()
        .find(|pair| {
            pair.replies.iter().any(|reply| reply.san == "Nf3")
                && pair.replies.iter().any(|reply| reply.san == "e4")
        })
        .context("expected pair")?;
    let keep = pair
        .replies
        .iter()
        .position(|reply| reply.san == "e4")
        .unwrap();
    let edit = Edit {
        address: pair.address,
        keep,
    };
    let error = edit
        .prepare(&db, &|| false)
        .err()
        .context("the surviving source is required")?;
    assert!(error.is::<opening_replacement::SourceWouldDisappear>());
    Ok(())
}

#[test]
fn ranks_comparable_scores_from_the_repertoire_side() {
    let cp = |white| wire::Score::Centipawns { white };
    let board = |saved, alternative, best| BoardEvidence {
        saved: Line {
            score: cp(saved),
            variation: String::new(),
        },
        alternative: Line {
            score: cp(alternative),
            variation: String::new(),
        },
        best: cp(best),
        best_san: String::new(),
        gain_cp: None,
    };
    let fixture = [board(-20, -30, -49), board(25, -25, -30)];
    assert!(matches!(
        assess(&fixture, wire::Side::Black),
        Assessment::Prefer { keep: 0 }
    ));
    let either = [board(-20, -30, -51), board(25, -25, -30)];
    assert!(matches!(
        assess(&either, wire::Side::Black),
        Assessment::Mixed
    ));
    let split = [board(-40, -30, -49), board(-30, 20, -30)];
    assert!(matches!(
        assess(&split, wire::Side::Black),
        Assessment::EachFavorsOwn
    ));
}

#[test]
fn addressed_pairs_and_cursors_cannot_escape_scan_scope() -> Result<()> {
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("fixture.sqlite");
    let mut db = Database::init(&path)?;
    let line = "1. e4 c5 2. Nf3 Nc6 3. d4 cxd4 4. Nxd4 *";
    let first_book = opening(&db, "First book", line, None)?;
    let second_book = opening(&db, "Second book", line, None)?;
    let first = Basis::read(&db, request(&db, first_book)?.selection)?;
    let second = Basis::read(&db, request(&db, second_book)?.selection)?;
    assert_eq!((first.replies, first.lines), (second.replies, second.lines));
    let route = chess::parse_gap_pgn(line)?.main;
    let mut positions =
        [0, 6].map(|ply| chess::position_id(&chess::board_at(&route, ply).unwrap()));
    positions.sort();
    let pair = Address {
        basis: first.clone(),
        positions: positions.clone(),
    };
    assert!(matches!(
        load_pair(&db, &pair)
            .err()
            .and_then(|error| error.downcast().ok()),
        Some(Rejected::Invalid)
    ));
    let next = ScanRequest {
        selection: second.selection,
        after: Some(ScanPage {
            basis: first,
            cursor: similarity::PairCursor {
                distance: 4,
                positions,
            },
        }),
    };
    assert!(matches!(
        scan_repertoire(&mut db, next, &|| false)
            .err()
            .and_then(|error| error.downcast().ok()),
        Some(Rejected::Stale)
    ));
    Ok(())
}
