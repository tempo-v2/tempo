use crate::{chess, db, full_line::PublishedExercise, full_line_store, study::Conflict};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;
use std::{collections::BTreeMap, path::Path};

pub fn import(db: &mut Connection, file: &Path) -> Result<ImportReport> {
    use std::io::Read;
    const MAX_ARTIFACT: usize = 128 * 1024 * 1024;
    let mut bytes = Vec::new();
    std::fs::File::open(file)?
        .take(MAX_ARTIFACT as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_ARTIFACT,
        "Lichess catalog exceeds 128 MiB"
    );
    ensure!(
        bytes.starts_with(b"SQLite format 3\0"),
        "Expected a SQLite catalog"
    );
    let artifact = blake3::hash(&bytes).to_hex().to_string();
    use std::io::Write;
    let mut copy = tempfile::NamedTempFile::new()?;
    copy.write_all(&bytes)?;
    let snapshot = Connection::open_with_flags(copy.path(), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    snapshot.execute_batch("PRAGMA trusted_schema=OFF;")?;
    let format: String =
        snapshot.query_row("SELECT value FROM metadata WHERE key='format'", [], |r| {
            r.get(0)
        })?;
    ensure!(format == "1", "Unsupported Lichess catalog format");
    let source: String = snapshot.query_row(
        "SELECT value FROM metadata WHERE key='source_sha256'",
        [],
        |r| r.get(0),
    )?;
    ensure!(
        source.len() == 64 && source.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid source checksum"
    );
    let mut puzzles = BTreeMap::new();
    let mut query = snapshot.prepare("SELECT puzzle_id,rating,source_fen,source_moves,solver_fen,tags FROM puzzles ORDER BY puzzle_id")?;
    for row in query.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
        ))
    })? {
        let (id, rating, fen, moves, solver, tags) = row?;
        ensure!(
            id.len() == 5 && id.bytes().all(|b| b.is_ascii_alphanumeric()) && rating >= 1000,
            "Invalid puzzle identity or rating"
        );
        let route = chess::Route {
            fen,
            moves: moves.split_whitespace().map(str::to_owned).collect(),
        };
        ensure!(route.moves.len() >= 2, "Missing solver move for {id}");
        let solver_fen = chess::fen(&chess::board_at(&route, 1)?);
        ensure!(
            solver_fen == chess::fen(&chess::position(&solver)?),
            "Setup disagrees for {id}"
        );
        let route = chess::Route {
            fen: solver_fen,
            moves: route.moves.into_iter().skip(1).collect(),
        };
        let solution = serde_json::to_string(&route.moves)?;
        let version = chess::id(&["lichess-solution-v1", &route.fen, &solution]);
        let exercise = PublishedExercise::from_legacy_pack(id.clone(), version, route)
            .with_context(|| format!("Invalid line for {id}"))?;
        ensure!(
            puzzles.insert(id, (rating, exercise, tags)).is_none(),
            "Duplicate puzzle"
        );
    }
    let mut packs = Vec::new();
    let mut query = snapshot
        .prepare("SELECT theme,rating_min,rating_end FROM packs ORDER BY theme,rating_min")?;
    let mut previous: Option<(String, Option<i64>)> = None;
    for row in query.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, Option<i64>>(2)?,
        ))
    })? {
        let (theme, band, ceiling) = row?;
        let expected = match &previous {
            Some((key, end)) if *key == theme => *end,
            _ => Some(1000),
        };
        ensure!(
            Some(band) == expected
                && band.checked_add(100).is_some()
                && ceiling.is_none_or(|end| end == band + 100)
                && !theme.is_empty()
                && theme.len() <= 40
                && theme.bytes().all(|b| b.is_ascii_alphanumeric()),
            "Invalid pack band for {theme}"
        );
        let mut members=snapshot.prepare("SELECT position,puzzle_id FROM pack_puzzles WHERE theme=?1 AND rating_min=?2 ORDER BY position")?;
        let members = members
            .query_map(params![theme, band], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ensure!(members.len() == 20, "Incomplete {theme} pack at {band}");
        let mut last_rating = band;
        for (index, (position, id)) in members.iter().enumerate() {
            let (rating, _, tags) = puzzles.get(id).context("Missing pack member")?;
            ensure!(
                *position == index as i64 + 1
                    && *rating >= last_rating
                    && ceiling.is_none_or(|end| *rating < end)
                    && (theme == "mix" || tags.split_whitespace().any(|tag| tag == theme)),
                "Invalid member of {theme} pack at {band}"
            );
            last_rating = *rating;
        }
        previous = Some((theme.clone(), ceiling));
        packs.push((theme, band, ceiling, members));
    }
    ensure!(!packs.is_empty(), "Catalog contains no packs");
    let report = ImportReport {
        packs: packs.len(),
        puzzles: puzzles.len(),
        artifact: artifact.clone(),
    };
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if revision(&tx)?.as_deref() == Some(&artifact) {
        return Ok(report);
    }
    tx.execute("DELETE FROM lichess_packs", [])?;
    for (_, exercise, _) in puzzles.values() {
        full_line_store::publish(&tx, exercise)?;
    }
    for (theme, band, ceiling, members) in packs {
        tx.execute(
            "INSERT INTO lichess_packs VALUES (?1,?2,?3)",
            params![theme, band, ceiling],
        )?;
        for (position, id) in members {
            let (rating, exercise, _) = &puzzles[&id];
            tx.execute(
                "INSERT INTO lichess_members VALUES (?1,?2,?3,?4,?5,?6)",
                params![theme, band, position, id, exercise.version(), rating],
            )?;
        }
    }
    tx.execute("INSERT INTO lichess_catalog VALUES (1,?1,?2) ON CONFLICT(singleton) DO UPDATE SET artifact=excluded.artifact,source=excluded.source",params![artifact,source])?;
    tx.commit()?;
    Ok(report)
}

#[derive(Serialize)]
pub struct ImportReport {
    packs: usize,
    puzzles: usize,
    artifact: String,
}

fn revision(db: &Connection) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT artifact FROM lichess_catalog WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .optional()?)
}

pub fn member_version(db: &Connection, puzzle: &str, revision: &str) -> Result<String> {
    Ok(db
        .query_row(
            "SELECT m.version FROM lichess_members m CROSS JOIN lichess_catalog c
         WHERE m.puzzle=?1 AND c.artifact=?2 LIMIT 1",
            params![puzzle, revision],
            |row| row.get(0),
        )
        .optional()?
        .ok_or(Conflict::PackChanged)?)
}

#[derive(Serialize)]
pub struct Index {
    dataset: String,
    revision: Option<String>,
    themes: Vec<Theme>,
}
#[derive(Serialize)]
struct Theme {
    key: String,
    packs: usize,
}
pub fn index(db: &Connection) -> Result<Index> {
    let mut q = db.prepare(
        "SELECT theme,count(*) FROM lichess_packs GROUP BY theme ORDER BY theme LIMIT 200",
    )?;
    let themes = q
        .query_map([], |r| {
            Ok(Theme {
                key: r.get(0)?,
                packs: r.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Index {
        dataset: db::dataset(db)?,
        revision: revision(db)?,
        themes,
    })
}
#[derive(Serialize)]
pub struct ThemePacks {
    revision: Option<String>,
    packs: Vec<Pack>,
}
#[derive(Serialize)]
struct Pack {
    band: i64,
    ceiling: Option<i64>,
    done: usize,
}
pub fn theme(db: &Connection, key: &str, after: i64) -> Result<ThemePacks> {
    let mut q=db.prepare("SELECT p.band,p.ceiling,(SELECT count(*) FROM lichess_members m JOIN lichess_cards c ON c.puzzle=m.puzzle WHERE m.theme=p.theme AND m.band=p.band) FROM lichess_packs p WHERE p.theme=?1 AND p.band>?2 ORDER BY p.band LIMIT 50")?;
    let packs = q
        .query_map(params![key, after], |r| {
            Ok(Pack {
                band: r.get(0)?,
                ceiling: r.get(1)?,
                done: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ThemePacks {
        revision: revision(db)?,
        packs,
    })
}
#[derive(Serialize)]
pub struct Members {
    revision: Option<String>,
    pub(crate) puzzles: Vec<Member>,
}
#[derive(Serialize)]
pub(crate) struct Member {
    pub(crate) puzzle: String,
    rating: i64,
    done: bool,
    pub(crate) resume: bool,
}
pub fn members(db: &Connection, key: &str, band: i64) -> Result<Members> {
    let mut q = db.prepare("SELECT m.puzzle,m.rating,c.card IS NOT NULL FROM lichess_members m LEFT JOIN lichess_cards c ON c.puzzle=m.puzzle WHERE m.theme=?1 AND m.band=?2 ORDER BY m.position")?;
    let puzzles = q.query_map(params![key, band], |r| Ok(Member {
        puzzle: r.get(0)?, rating: r.get(1)?, done: r.get(2)?, resume: false,
    }))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Members {
        revision: revision(db)?,
        puzzles,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        full_line::Move,
        lichess_play,
        review::{self, FullLineSurface},
    };

    fn artifact(path: &Path, first_move: &str, start_id: i64, size: i64) -> Result<()> {
        let db = Connection::open(path)?;
        db.execute_batch(
            "CREATE TABLE metadata(key,value); CREATE TABLE packs(theme,rating_min,rating_end);
            CREATE TABLE pack_puzzles(theme,rating_min,position,puzzle_id);
            CREATE TABLE puzzles(puzzle_id,rating,source_fen,source_moves,solver_fen,tags);",
        )?;
        db.execute(
            "INSERT INTO metadata VALUES ('format','1'),('source_sha256',?1)",
            ["a".repeat(64)],
        )?;
        db.execute("INSERT INTO packs VALUES ('fork',1000,1100)", [])?;
        let source = chess::Route {
            fen: chess::fen(&chess::position("")?),
            moves: vec!["e2e4".into()],
        };
        let solver = chess::fen(&chess::board_at(&source, 1)?);
        for offset in 0..size {
            let id = format!("{:05}", offset + start_id);
            db.execute(
                "INSERT INTO puzzles VALUES (?1,1000,?2,?3,?4,'fork')",
                params![id, source.fen, format!("e2e4 {first_move} g1f3"), solver],
            )?;
            db.execute(
                "INSERT INTO pack_puzzles VALUES ('fork',1000,?1,?2)",
                params![offset + 1, id],
            )?;
        }
        Ok(())
    }

    #[test]
    fn another_source_with_the_same_local_key_keeps_pack_and_study_independent() -> Result<()> {
        use crate::{
            queue_store,
            study::{Activity, Next},
        };
        let files = tempfile::tempdir()?;
        let base = files.path().join("pack.sqlite3");
        artifact(&base, "e7e5", 0, 20)?;
        let mut db = db::Database::init(&files.path().join("tempo.sqlite3"))?;
        let pack = import(&mut db, &base)?;
        let exercise = PublishedExercise::from_source(
            "fixture",
            "00000",
            "2".into(),
            chess::Route {
                fen: chess::fen(&chess::position("")?),
                moves: vec!["d2d4".into()],
            },
        )?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        full_line_store::publish(&tx, &exercise)?;
        full_line_store::register_card(&tx, &exercise, "Independent exercise")?;
        tx.commit()?;
        while !queue_store::seed_batch(&mut db)? {}
        crate::daily_store::prepare_test_day(&mut db, chrono::Utc::now().timestamp())?;

        let member = members(&db, "fork", 1000)?
            .puzzles
            .into_iter()
            .find(|p| p.puzzle == "00000")
            .unwrap();
        assert!(!member.done);
        let dataset = db::dataset(&db)?;
        let pack_play = lichess_play::start(
            &mut db,
            serde_json::from_value(serde_json::json!({
                "puzzle":"00000","request":"00000000-0000-0000-0000-000000000000",
                "revision":pack.artifact,"dataset":dataset,"practice":false,
            }))?,
        )?;
        assert_eq!(pack_play.puzzle, "00000");
        assert_eq!(pack_play.color, "black");

        let issued = review::next(
            &mut db,
            Next {
                after: None,
                dataset: None,
            },
        )?
        .unwrap();
        let Activity::FullLine { puzzle, .. } = issued.activity else {
            panic!("The independent exercise must issue a full line");
        };
        assert_eq!(puzzle.puzzle, "fixture:00000");
        assert_eq!(puzzle.color, "white");
        Ok(())
    }

    #[tokio::test]
    async fn pack_member_projection_resumes_missed_first_play_without_catalog_reading_play_state() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let files = tempfile::tempdir()?;
        let pack = files.path().join("pack.sqlite3");
        let path = files.path().join("tempo.sqlite3");
        artifact(&pack, "e7e5", 0, 20)?;
        let mut db = db::Database::init(&path)?;
        let catalog = import(&mut db, &pack)?;
        let dataset = db::dataset(&db)?;
        let play = lichess_play::start(&mut db, serde_json::from_value(serde_json::json!({
            "puzzle":"00000","request":"00000000-0000-0000-0000-000000000000",
            "revision":catalog.artifact,"dataset":dataset,"practice":false,
        }))?)?;
        let missed = review::move_full_line(&mut db, Move {
            dataset: dataset.clone(), play: play.play, step: 0, played: None,
        }, FullLineSurface::Tactics { first_card: lichess_play::first_card })?;
        let correction = missed.view.correction.expect("first-play correction");
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|event: AuthContext<'_>| match event.action {
            AuthAction::Read { table_name: "lichess_plays" | "tactic_correction" | "tactic_correction_receipt", .. } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        // Catalog membership is readable even while the play owner has a correction.
        assert!(members(&db, "fork", 1000)?.puzzles.iter().find(|m| m.puzzle=="00000").unwrap().done);
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        let query = crate::db::interactive::queries::pack_members(path);
        let read = || query.execute(("fork".into(),1000));
        let before: serde_json::Value = serde_json::from_slice(&read().await?)?;
        let member = before["puzzles"].as_array().unwrap().iter().find(|m| m["puzzle"]=="00000").unwrap();
        assert_eq!(member["resume"], true);
        let corrected = review::correct_tactic(&mut db, crate::tactic_correction::Command {
            dataset, activity: play.play, step: correction.step, played: correction.guide.unwrap(),
        }, "puzzle", false)?;
        assert!(corrected.guide.is_none());
        let after: serde_json::Value = serde_json::from_slice(&read().await?)?;
        let member = after["puzzles"].as_array().unwrap().iter().find(|m| m["puzzle"]=="00000").unwrap();
        assert_eq!(member["done"], true);
        assert_eq!(member["resume"], false);
        Ok(())
    }

    #[test]
    fn publication_preserves_issued_answers_and_never_admits_by_import() -> Result<()> {
        let files = tempfile::tempdir()?;
        let base = files.path().join("base?#.sqlite3");
        let next = files.path().join("refresh.sqlite3");
        let invalid = files.path().join("invalid.sqlite3");
        artifact(&base, "e7e5", 0, 20)?;
        artifact(&next, "c7c5", 1, 20)?;
        artifact(&invalid, "c7c5", 1, 19)?;
        let mut db = db::Database::init(&files.path().join("tempo.sqlite3"))?;
        let first = import(&mut db, &base)?;
        assert_eq!(import(&mut db, &base)?.artifact, first.artifact);
        let dataset = db::dataset(&db)?;
        let start = |puzzle: &str, request: &str, revision: &str| {
            serde_json::from_value(serde_json::json!({
                "puzzle":puzzle,"request":request,"revision":revision,"dataset":dataset,"practice":false,
            }))
        };
        let removed = lichess_play::start(
            &mut db,
            start(
                "00000",
                "00000000-0000-0000-0000-000000000000",
                &first.artifact,
            )?,
        )?;
        let changed = lichess_play::start(
            &mut db,
            start(
                "00001",
                "00000000-0000-0000-0000-000000000001",
                &first.artifact,
            )?,
        )?;
        assert!(import(&mut db, &invalid).is_err());
        assert_eq!(revision(&db)?.as_deref(), Some(first.artifact.as_str()));
        import(&mut db, &next)?;
        let replayed = lichess_play::start(
            &mut db,
            start(
                "00000",
                "00000000-0000-0000-0000-000000000000",
                &first.artifact,
            )?,
        )?;
        assert_eq!(
            serde_json::to_value(&replayed)?,
            serde_json::to_value(&removed)?
        );

        assert_eq!(
            db.query_row("SELECT count(*) FROM cards", [], |r| r.get::<_, i64>(0))?,
            0
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM learning", [], |r| r.get::<_, i64>(0))?,
            0
        );
        assert_eq!(full_line_store::pending(&db, 0)?.len(), 2);
        assert_eq!(
            full_line_store::resume_tactics(&db, removed.play)?.fen,
            removed.fen
        );
        let answer = |played: &str| Move {
            dataset: dataset.clone(),
            play: changed.play,
            step: 0,
            played: Some(played.into()),
        };
        let solved = review::move_full_line(
            &mut db,
            answer("e7e5"),
            FullLineSurface::Tactics {
                first_card: lichess_play::first_card,
            },
        )?;
        assert_eq!(serde_json::to_value(solved.view.result)?["rating"], "Good");
        assert_eq!(
            db.query_row("SELECT count(*) FROM learning", [], |r| r.get::<_, i64>(0))?,
            1
        );
        assert!(matches!(
            review::move_full_line(
                &mut db,
                answer("c7c5"),
                FullLineSurface::Tactics {
                    first_card: lichess_play::first_card
                }
            )
            .err()
            .unwrap()
            .downcast_ref::<Conflict>(),
            Some(Conflict::Submission)
        ));
        Ok(())
    }

    #[test]
    fn retained_start_requires_proof_of_the_issued_revision() -> Result<()> {
        let files = tempfile::tempdir()?;
        let file = files.path().join("pack.db");
        artifact(&file, "e7e5", 0, 20)?;
        let mut db = db::Database::init(&files.path().join("tempo.db"))?;
        let pack = import(&mut db, &file)?;
        let dataset = db::dataset(&db)?;
        let request = "00000000-0000-0000-0000-000000000011";
        let command = |revision: &str| serde_json::from_value(serde_json::json!({
            "dataset":dataset, "request":request, "revision":revision,
            "puzzle":"00000", "practice":false,
        }));
        let play = lichess_play::accept_start(&mut db, command(&pack.artifact)?)?;
        let writes = db.total_changes();
        assert_eq!(lichess_play::accept_start(&mut db, command(&pack.artifact)?)?, play);
        assert!(lichess_play::accept_start(&mut db, command("different")?).is_err());
        assert_eq!(db.total_changes(), writes);
        // The pre-13 ALTER left existing Start revisions unknown.
        assert_eq!(db.execute("UPDATE lichess_starts SET revision=NULL WHERE request=?1", [request])?, 1);
        let writes = db.total_changes();
        for revision in ["different", &pack.artifact, ""] {
            let result = lichess_play::accept_start(&mut db, command(revision)?);
            assert!(matches!(result.as_ref().err().and_then(|e| e.downcast_ref::<crate::study::Conflict>()),
                Some(crate::study::Conflict::Submission)), "unproven revision {revision:?} returned {result:?}");
        }
        assert_eq!(full_line_store::resume_tactics(&db, play)?.play, play);
        assert_eq!(full_line_store::pending(&db, 0)?.len(), 1);
        assert_eq!(db.total_changes(), writes);
        Ok(())
    }

    #[test]
    fn pack_first_learns_and_practice_only_grades_misses() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let files = tempfile::tempdir()?;
        let file = files.path().join("pack.db");
        artifact(&file, "e7e5", 0, 20)?;
        let mut db = db::Database::init(&files.path().join("tempo.db"))?;
        let pack = import(&mut db, &file)?;
        let dataset = db::dataset(&db)?;
        let launch = |db: &mut Connection, n, practice| -> Result<i64> {
            let request = serde_json::json!({
                "dataset":dataset,"request": format!("00000000-0000-0000-0000-{n:012}"),
                "revision":pack.artifact,"puzzle":"00000","practice":practice,
            });
            Ok(lichess_play::start(db, serde_json::from_value(request)?)?.play)
        };
        let answer = |db: &mut Connection, play, correct: bool| -> Result<_> {
            let reply = review::move_full_line(db, Move {
                dataset:dataset.clone(), play, step:0, played:correct.then(|| "e7e5".to_owned()),
            }, FullLineSurface::Tactics {first_card:lichess_play::first_card})?;
            Ok(serde_json::to_value(reply.view.result.unwrap())?)
        };
        let first = launch(&mut db, 1, false)?;
        assert!(answer(&mut db, first, true)?["due_day"].is_string());
        let card = lichess_play::first_card("00000").id;
        let initial = db::learning_snapshot(&db, &card)?;
        assert!(initial.is_some());
        let miss = launch(&mut db, 2, true)?;
        let result = answer(&mut db, miss, false)?;
        assert_eq!(result["game_study"], "review_queued");
        let writes = db.total_changes();
        assert_eq!(answer(&mut db, miss, false)?, result);
        assert_eq!(writes, db.total_changes());
        let failed = db::learning_snapshot(&db, &card)?;
        assert_ne!(initial, failed);
        let pending = |db: &Connection| db.query_row(
            "SELECT obligation FROM queue_pending WHERE card_id=?1", [&card], |r| r.get::<_, i64>(0));
        assert_eq!(pending(&db)?, -miss);
        let repeat = launch(&mut db, 3, true)?;
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read {table_name: "learning" | "queue_pending" | "prepared_queue" |
                "game_puzzle_tactics_grade" | "game_puzzle_drills" | "game_puzzle_collection", ..} => Authorization::Deny,
            AuthAction::Insert {table_name} | AuthAction::Update {table_name,..} | AuthAction::Delete {table_name}
                if !matches!(table_name, "lichess_plays" | "lichess_moves") => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let solved = answer(&mut db, repeat, true)?;
        assert_eq!(solved["rating"], "Good");
        assert!(solved["due_day"].is_null() && solved["game_study"].is_null());
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        assert_eq!(pending(&db)?, -miss);
        assert_eq!(db::learning_snapshot(&db, &card)?, failed);
        Ok(())
    }
}
