//! Openings prepares authored branch evidence independently of Study and Queue.
use crate::{catalog, chess, db, opening_variants, writer::Writer};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};
use tokio::sync::watch;

const MAX_WITNESSES: usize = 65_536;
const MAX_SNAPSHOT_ROWS: usize = 2_048;
const MAX_SNAPSHOT_BYTES: usize = 16 * 1024;
const WRITE_CHUNK: usize = 128;
const DEADLINE: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_secs(5);

type IssuedRetries = BTreeMap<usize, Vec<String>>;

pub(crate) fn issued_retries(
    db: &Connection,
    repertoire: &str,
    color: &str,
    prompts: &[(usize, &str, &str)],
) -> IssuedRetries {
    read_retries(db, repertoire, color, prompts).unwrap_or_default()
}

fn read_retries(
    db: &Connection,
    repertoire: &str,
    color: &str,
    prompts: &[(usize, &str, &str)],
) -> Result<IssuedRetries> {
    if prompts.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut query = db.prepare_cached(
        "SELECT json_extract(p.value,'$[0]'),a.movement,a.repertoire,w.movement
         FROM opening_study_branch_basis b
         CROSS JOIN json_each(?3) p
         CROSS JOIN opening_study_branch w
           ON (w.generation,w.color,w.prefix,w.repertoire,w.movement)=
              (b.ready,?2,json_extract(p.value,'$[1]'),?1,json_extract(p.value,'$[2]'))
         CROSS JOIN opening_study_branch a
           ON (a.generation,a.color,a.prefix)=(w.generation,w.color,w.prefix)
         WHERE b.singleton=1 AND b.ready=b.source
         LIMIT ?4",
    )?;
    let mut rows = query.query((
        repertoire,
        color,
        serde_json::to_string(&prompts)?,
        MAX_SNAPSHOT_ROWS + 1,
    ))?;
    let mut retries: IssuedRetries = BTreeMap::new();
    let mut count = 0;
    while let Some(row) = rows.next()? {
        count += 1;
        ensure!(
            count <= MAX_SNAPSHOT_ROWS,
            "Opening branch snapshot row limit"
        );
        if row.get_ref(2)?.as_str()? == repertoire
            || row.get_ref(1)?.as_str()? == row.get_ref(3)?.as_str()?
        {
            continue;
        }
        let index = row.get::<_, usize>(0)?;
        let movement = row.get::<_, String>(1)?;
        let moves = retries.entry(index).or_default();
        if !moves.contains(&movement) {
            moves.push(movement);
        }
    }
    ensure!(
        serde_json::to_vec(&retries)?.len() <= MAX_SNAPSHOT_BYTES,
        "Opening branch snapshot byte limit"
    );
    Ok(retries)
}

#[derive(Ord, PartialOrd, Eq, PartialEq, Clone)]
struct Witness {
    color: String,
    prefix: String,
    repertoire: String,
    movement: String,
}

fn basis(db: &Connection) -> Result<(i64, Option<i64>)> {
    Ok(db.query_row(
        "SELECT source,ready FROM opening_study_branch_basis WHERE singleton=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}

fn build(db: &Connection, stopped: &dyn Fn() -> bool) -> Result<BTreeSet<Witness>> {
    let budget = opening_variants::BranchCaptureBudget::new();
    let mut heads = db.prepare(
        "SELECT repertoire,color FROM opening_catalog_head WHERE repertoire<>''
         ORDER BY repertoire,color LIMIT ?1",
    )?;
    let heads = heads
        .query_map([budget.scope_lookahead()], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    budget.scopes(heads.len())?;
    let mut witnesses = BTreeSet::new();
    for (repertoire, color) in heads {
        let mut lookup = db.prepare_cached(
            "SELECT CASE WHEN octet_length(answers)<=4096 THEN answers END
             FROM active_opening_position WHERE (repertoire_id,color,position_id)=(?1,?2,?3)",
        )?;
        let mut active = HashMap::<String, Option<Vec<String>>>::new();
        let mut visit =
            |owner: &str, route: chess::Route, start_at: usize, only_anchor: bool| -> Result<()> {
                budget.plies(route.moves.len())?;
                let mut board = chess::position(&route.fen)?;
                let mut prefix = chess::opening_prefix_root(&board);
                for (ply, raw) in route.moves.iter().enumerate() {
                    ensure!(!stopped(), "Opening branch preparation expired");
                    let movement = chess::parse_move(&board, raw)?;
                    let canonical = chess::uci(movement);
                    if chess::color_name(board.turn()) == color {
                        let authored = if only_anchor {
                            ply == start_at
                        } else {
                            let position = chess::position_id(&board);
                            if !active.contains_key(&position) {
                                budget.reply()?;
                                let text = lookup
                                    .query_row((&repertoire, &color, &position), |r| {
                                        r.get::<_, Option<String>>(0)
                                    })
                                    .optional()?
                                    .flatten();
                                let answers = text
                                    .map(|text| serde_json::from_str::<Vec<String>>(&text))
                                    .transpose()?;
                                active.insert(position.clone(), answers);
                            }
                            let answers = active[&position].as_ref();
                            if answers.is_some_and(|answers| !answers.contains(&canonical)) {
                                break;
                            }
                            ply >= start_at && answers.is_some()
                        };
                        if authored {
                            witnesses.insert(Witness {
                                color: color.clone(),
                                prefix: prefix.clone(),
                                repertoire: owner.to_owned(),
                                movement: canonical.clone(),
                            });
                            ensure!(
                                witnesses.len() <= MAX_WITNESSES,
                                "Opening branch witness limit"
                            );
                        }
                    }
                    prefix = chess::extend_opening_prefix(&prefix, &canonical);
                    board.play_unchecked(movement);
                }
                Ok(())
            };
        ensure!(
            catalog::visit_game_pattern_routes(
                db,
                &repertoire,
                &color,
                stopped,
                |route, start_at| { visit(&repertoire, route, start_at, false) }
            )?,
            "Opening branch route limit"
        );
        opening_variants::visit_study_overrides(
            db,
            &repertoire,
            &color,
            stopped,
            &budget,
            |id, route, ply| visit(id, route, ply, true),
        )?;
    }
    Ok(witnesses)
}

fn write<T: Send + 'static>(
    writer: &Writer,
    shutdown: &watch::Receiver<bool>,
    deadline: Instant,
    mut work: impl FnMut(&Connection) -> Result<T> + Send + 'static,
) -> Result<T> {
    writer.recovery_until(deadline, shutdown, move |db| {
        ensure!(
            Instant::now() < deadline,
            "Opening branch publication expired"
        );
        let previous: u64 = db.pragma_query_value(None, "busy_timeout", |row| row.get(0))?;
        db.busy_timeout(Duration::ZERO)?;
        db.progress_handler(100, Some(move || Instant::now() >= deadline));
        let result = (|| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let result = work(&tx)?;
            ensure!(
                Instant::now() < deadline,
                "Opening branch publication expired"
            );
            tx.commit()?;
            Ok(result)
        })();
        db.progress_handler(0, None::<fn() -> bool>);
        db.busy_timeout(Duration::from_millis(previous))?;
        result
    })
}

fn reclaim(writer: &Writer, shutdown: &watch::Receiver<bool>, deadline: Instant) -> Result<()> {
    while write(writer, shutdown, deadline, |db| {
        Ok(db.execute(
            "DELETE FROM opening_study_branch
             WHERE (generation,color,prefix,repertoire,movement) IN (
               SELECT generation,color,prefix,repertoire,movement FROM opening_study_branch
               WHERE generation < (SELECT source FROM opening_study_branch_basis)
               ORDER BY generation,color,prefix,repertoire,movement LIMIT ?1
             )",
            [WRITE_CHUNK],
        )?)
    })? == WRITE_CHUNK
    {}
    Ok(())
}

fn refresh(
    db: &mut Connection,
    writer: &Writer,
    shutdown: &watch::Receiver<bool>,
    deadline: Instant,
) -> Result<()> {
    let stopped = || *shutdown.borrow() || Instant::now() >= deadline;
    let (source, ready) = basis(db)?;
    let obsolete = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM opening_study_branch WHERE generation<?1)",
        [source],
        |r| r.get::<_, bool>(0),
    )?;
    if obsolete {
        reclaim(writer, shutdown, deadline)?;
    }
    if ready == Some(source) {
        return Ok(());
    }
    let tx = db.transaction()?;
    ensure!(basis(&tx)?.0 == source, "Opening branch source changed");
    let witnesses = build(&tx, &stopped)?;
    tx.commit()?;
    // Clear an interrupted attempt at this generation before staging it again.
    while write(writer, shutdown, deadline, move |db| {
        ensure!(basis(db)?.0 == source, "Opening branch source changed");
        Ok(db.execute(
            "DELETE FROM opening_study_branch
             WHERE (generation,color,prefix,repertoire,movement) IN (
               SELECT generation,color,prefix,repertoire,movement FROM opening_study_branch
               WHERE generation=?1 LIMIT ?2
             )",
            (source, WRITE_CHUNK),
        )?)
    })? == WRITE_CHUNK
    {}
    let expected = witnesses.len();
    let mut staged = 0;
    let mut witnesses = witnesses.into_iter();
    loop {
        let batch: Vec<_> = witnesses.by_ref().take(WRITE_CHUNK).collect();
        if batch.is_empty() {
            break;
        }
        staged += write(writer, shutdown, deadline, move |db| {
            ensure!(basis(db)?.0 == source, "Opening branch source changed");
            let mut insert =
                db.prepare_cached("INSERT INTO opening_study_branch VALUES(?1,?2,?3,?4,?5)")?;
            for witness in &batch {
                insert.execute(params![
                    source,
                    witness.color,
                    witness.prefix,
                    witness.repertoire,
                    witness.movement
                ])?;
            }
            Ok(batch.len())
        })?;
    }
    ensure!(staged == expected, "Opening branch generation incomplete");
    write(writer, shutdown, deadline, move |db| {
        ensure!(
            db.execute(
                "UPDATE opening_study_branch_basis SET ready=?1 WHERE singleton=1 AND source=?1",
                [source],
            )? == 1,
            "Opening branch source changed"
        );
        Ok(())
    })?;
    reclaim(writer, shutdown, deadline)
}

pub(crate) fn start(
    path: PathBuf,
    writer: Writer,
    mut shutdown: watch::Receiver<bool>,
) -> std::io::Result<thread::JoinHandle<()>> {
    let runtime = tokio::runtime::Handle::current();
    thread::Builder::new()
        .name("tempo-opening-branches".into())
        .spawn(move || {
            let _runtime = runtime.enter();
            let Ok(mut db) = db::Database::read_with_busy_timeout(&path, Duration::ZERO) else {
                return;
            };
            while !*shutdown.borrow() {
                let deadline = Instant::now() + DEADLINE;
                let cancel = shutdown.clone();
                db.progress_handler(
                    1000,
                    Some(move || *cancel.borrow() || Instant::now() >= deadline),
                );
                let started = Instant::now();
                let result = refresh(&mut db, &writer, &shutdown, deadline);
                use tempo_activity_wire::{timing, Operation, Outcome};
                timing(Operation::OpeningPreparation, if result.is_ok() { Outcome::Ok } else { Outcome::Failed }, started.elapsed());
                if let Err(error) = result && !*shutdown.borrow()
                {
                    eprintln!("Opening branch preparation: {error:#}");
                }
                db.progress_handler(0, None::<fn() -> bool>);
                runtime.block_on(async {
                    tokio::select! {
                        _ = shutdown.changed() => {},
                        _ = tokio::time::sleep(POLL) => {},
                    }
                });
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn optional_writer_shutdown_preserves_head() -> Result<()> {
        tokio::task::spawn_blocking(|| -> Result<()> {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("shutdown.sqlite");
            let db = db::Database::init(&path)?;
            db.execute("UPDATE opening_study_branch_basis SET ready=NULL", [])?;
            let shutdown = crate::writer::report_tests::cancel_on_write(&db, "opening_study_branch_basis");
            let writer = crate::writer::Writer::start(db, None)?;
            let mut read = db::Database::read(&path)?;
            let deadline = Instant::now() + Duration::from_secs(2);
            let result = refresh(&mut read, &writer, &shutdown, deadline);
            assert!(*shutdown.borrow());
            assert_eq!(basis(&read)?.1, None);
            assert!(result.unwrap_err().is::<crate::writer::Unavailable>());
            Ok(())
        }).await?
    }

    use crate::{daily_store, opening_line, review, study::Next};
    use chrono::Utc;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use serde_json::{Value, json};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    fn deny_unissued_branch_reads(db: &Connection) -> Arc<AtomicUsize> {
        db.flush_prepared_statement_cache();
        let reads = Arc::new(AtomicUsize::new(0));
        let probe = reads.clone();
        db.authorizer(Some(move |ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read {
                table_name:
                    "opening_study_branch"
                    | "opening_study_branch_basis"
                    | "opening_variant"
                    | "opening_variant_line",
                ..
            } => {
                probe.fetch_add(1, Ordering::Relaxed);
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }));
        reads
    }

    fn save(db: &Connection, name: &str, color: &str, pgn: &str) -> Result<String> {
        catalog::save_opening(
            db,
            &catalog::OpeningInput {
                name: name.into(),
                color: color.into(),
                route: chess::parse_gap_pgn(pgn)?.main,
                start_at: 0,
            },
            None,
        )
    }

    fn command(view: &Value, action: Value) -> Result<opening_line::Command> {
        Ok(serde_json::from_value(json!({
            "dataset":view["dataset"], "run":view["opening"]["run"],
            "revision":view["opening"]["revision"], "action":action,
        }))?)
    }

    fn play(movement: &str) -> Value {
        json!({"kind":"play", "movement":movement, "repertoire_retry":true})
    }

    fn issue(db: &mut Connection, now: i64) -> Result<Value> {
        let next = Next {
            after: None,
            dataset: None,
        };
        Ok(serde_json::to_value(
            review::next_at(db, next, now)?.expect("scheduled opening"),
        )?)
    }

    #[test]
    fn expired_plays_never_count_as_first_guesses() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let mut db = db::Database::init(&folder.path().join("expired.sqlite"))?;
        save(&db, "Tested", "white", "1. Nf3")?;
        let mut now = Utc::now().timestamp() - 3 * 86_400;
        db.execute(
            "INSERT INTO learning SELECT id,5,3,?1,?2 FROM active_cards",
            (now - 86_400, now - 1),
        )?;
        while !crate::queue_store::seed_batch(&mut db)? {}
        // A stale Play is receipted as Changed even if its movement is illegal.
        // Neither submission is evidence and neither should block the next page.
        for movement in ["d2d4", "a1a8"] {
            daily_store::prepare_test_day(&mut db, now)?;
            let view = issue(&mut db, now)?;
            assert_eq!(view["opening"]["role"], "scheduled");
            now += 36 * 3600;
            let expired = review::opening_command_at(&mut db, command(&view, play(movement))?, now)?;
            assert_eq!(expired["view"]["opening"]["phase"], "changed");
            assert!(expired["view"]["opening"]["assessment"].is_null());
            review::opening_command_at(
                &mut db,
                command(&expired["view"], json!({"kind":"leave"}))?,
                now,
            )?;
        }
        daily_store::prepare_test_day(&mut db, now)?;
        let view = issue(&mut db, now)?;
        let valid = review::opening_command_at(&mut db, command(&view, play("e2e4"))?, now)?;
        assert_eq!(valid["view"]["opening"]["feedback"]["rating"], "Again");
        let through = opening_line::guess_high_water(&db)?;
        let (end, guesses) = opening_line::first_guesses(&db, 0, through, "2000-01-01")?;
        assert_eq!(end, through);
        assert_eq!(guesses.len(), 1);
        assert_eq!(guesses[0].occurrence, through);
        assert_eq!(guesses[0].expected, "g1f3");
        assert_eq!(guesses[0].played, "e2e4");
        Ok(())
    }

    #[tokio::test]
    async fn repertoire_branch_proof_through_study_and_receipts() -> Result<()> {
        for (tested, alternate, result, color, target, preseason) in [
            ("1. Nf3", "d2d4", "nudge", "white", "g1f3", false),
            ("1. Nf3", "d2d4", "stale", "white", "g1f3", false),
            (
                "1. Nf3 d5 2. d4 Nf6 3. c4",
                "e2e3",
                "nudge",
                "white",
                "c2c4",
                false,
            ),
            (
                "1. Nf3 d5 2. d4 Nf6 3. c4",
                "g2g3",
                "nudge",
                "white",
                "c2c4",
                false,
            ),
            (
                "1. Nf3 d5 2. d4 Nf6 3. c4",
                "c1f4",
                "again",
                "white",
                "c2c4",
                false,
            ),
            (
                "1. Nf3 d5 2. d4 Nf6 3. c4",
                "a2a3",
                "again",
                "white",
                "c2c4",
                false,
            ),
            ("1. e4 e5", "c7c5", "nudge", "black", "e7e5", false),
            ("1. Nf3", "d2d4", "again", "white", "g1f3", true),
            ("1. Nf3", "d2d4", "replay", "white", "g1f3", true),
        ] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("branches.sqlite");
            let mut db = if preseason {
                db::Database::predecessor(&path, 72)?
            } else {
                db::Database::init(&path)?
            };
            if preseason {
                db::Database::add_opening_focus_fixture(&db)?;
            }
            let tested_id = save(&db, "Tested", color, tested)?;
            if color == "white" {
                save(&db, "Transposed", color, "1. d4 Nf6 2. Nf3 d5 3. Bf4")?;
                save(&db, "Exact", color, "1. Nf3 d5 2. d4 Nf6 3. e3")?;
                if target == "c2c4" {
                    db.execute(
                        "INSERT INTO opening_variant(id,base,color,name) VALUES('linked',?1,'white','Linked')",
                        [&tested_id],
                    )?;
                    let line = opening_variants::Line {
                        route: chess::parse_gap_pgn("1. Nf3 d5 2. d4 Nf6 3. g3")?.main,
                        start_at: 4,
                        replaces: true,
                    };
                    let (line, _) = opening_variants::prepare_line(
                        &db,
                        &tested_id,
                        color,
                        "linked",
                        line,
                        &|| false,
                    )?;
                    opening_variants::insert_line(&db, "linked", &line)?;
                }
            } else {
                save(&db, "Sicilian", color, "1. e4 c5")?;
            }
            let now = Utc::now().timestamp();
            db.execute(
                "INSERT INTO learning SELECT id,5,3,?1,
                    CASE WHEN repertoire_id=?2 AND json_extract(answers,'$[0]')=?3 THEN ?4 ELSE ?5 END
                 FROM active_cards",
                (now - 86_400, &tested_id, target, now - 1, now + 86_400),
            )?;
            while !crate::queue_store::seed_batch(&mut db)? {}
            daily_store::prepare_test_day(&mut db, now)?;

            let predecessor_prompt = preseason.then(|| issue(&mut db, now)).transpose()?;
            if preseason {
                db.execute(
                    "UPDATE opening_session_run SET exercise=json_remove(exercise,'$.first_ply')
                     WHERE id=(SELECT run FROM opening_session_current)",
                    [],
                )?;
            }
            let predecessor_receipt = if result == "replay" {
                let view = predecessor_prompt
                    .as_ref()
                    .expect("predecessor issued before acceptance");
                let action = json!({"kind":"play","movement":alternate});
                let receipt = review::opening_command_at(&mut db, command(view, action)?, now)?;
                assert_eq!(receipt["view"]["opening"]["feedback"]["rating"], "Again");
                Some(receipt)
            } else {
                None
            };
            if preseason {
                db.execute(
                    "UPDATE opening_session_run SET exercise=json_remove(exercise,'$.source_epoch')
                     WHERE id=(SELECT run FROM opening_session_current)",
                    [],
                )?;
                db::Database::remove_opening_focus_fixture(&db)?;
            }
            drop(db);
            if preseason {
                db::Database::migrate_games(&path)?;
            }

            let writer = Writer::start(db::Database::open(&path)?, None)?;
            let (stop, stopped) = watch::channel(false);
            // Run the production snapshot, writer staging, and head publication on one turn.
            tokio::task::spawn_blocking({
                let path = path.clone();
                let writer = writer.clone();
                move || -> Result<()> {
                    let mut reader = db::Database::read_with_busy_timeout(&path, Duration::ZERO)?;
                    if alternate == "g2g3" {
                        reader.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
                            AuthAction::Read {
                                table_name: "opening_variant_line",
                                ..
                            } => Authorization::Deny,
                            _ => Authorization::Allow,
                        }));
                        assert!(
                            refresh(&mut reader, &writer, &stopped, Instant::now() + DEADLINE)
                                .is_err()
                        );
                        assert_eq!(basis(&reader)?.1, None);
                        reader.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
                    }
                    refresh(&mut reader, &writer, &stopped, Instant::now() + DEADLINE)
                }
            })
            .await??;
            stop.send_replace(true);
            writer.close();
            let mut db = db::Database::open(&path)?;
            if result == "stale" {
                let prior = basis(&db)?;
                let added = save(&db, "New branch", color, "1. e4")?;
                assert_ne!(added, tested_id);
                assert_eq!(basis(&db)?.1, prior.1);
                assert_ne!(basis(&db)?.0, prior.0);
                while !crate::queue_store::seed_batch(&mut db)? {}
                daily_store::prepare_test_day(&mut db, now)?;
            }
            let mut view = issue(&mut db, now)?;
            if let Some(predecessor) = predecessor_prompt {
                if let Some(receipt) = predecessor_receipt {
                    let writes = db.total_changes();
                    let action = json!({"kind":"play","movement":alternate});
                    assert_eq!(
                        review::opening_command_at(&mut db, command(&predecessor, action)?, now)?,
                        receipt
                    );
                    assert_eq!(db.total_changes(), writes);
                    assert_eq!(
                        view["opening"]["revision"],
                        receipt["view"]["opening"]["revision"]
                    );
                    assert_eq!(view["fen"], receipt["view"]["fen"]);
                    continue;
                }
                assert_eq!(view, predecessor);
            }
            if target == "c2c4" {
                if alternate == "e2e3" {
                    assert_eq!(view["opening"]["role"], "recall");
                    let before = db.total_changes();
                    let nudged =
                        review::opening_command_at(&mut db, command(&view, play("d2d4"))?, now)?;
                    assert_eq!(nudged["view"]["opening"]["repertoire_nudge"], true);
                    assert_eq!(db.total_changes() - before, 2);
                    view = nudged["view"].clone();
                }
                for prefix in ["g1f3", "d2d4"] {
                    let receipt =
                        review::opening_command_at(&mut db, command(&view, play(prefix))?, now)?;
                    assert!(receipt["view"]["opening"]["feedback"]["rating"].is_null());
                    view = review::opening_command_at(
                        &mut db,
                        command(&receipt["view"], json!({"kind":"advance"}))?,
                        now,
                    )?["view"]
                        .clone();
                }
            }
            assert_eq!(view["opening"]["role"], "scheduled");
            assert!(view["opening"].get("guide").is_none());
            assert!(view["opening"].get("repertoire_nudge").is_none());

            let reads = deny_unissued_branch_reads(&db);
            let writes = db.total_changes();
            let action = if preseason {
                json!({"kind":"play","movement":alternate})
            } else {
                play(alternate)
            };
            let receipt =
                review::opening_command_at(&mut db, command(&view, action.clone())?, now)?;
            assert_eq!(
                reads.load(Ordering::Relaxed),
                0,
                "Play attempted a branch read"
            );
            let after = &receipt["view"];
            assert_eq!(after["opening"]["index"], view["opening"]["index"]);
            if result == "nudge" {
                assert_eq!(
                    after["opening"]["repertoire_nudge"], true,
                    "{tested}, {alternate}"
                );
                assert_eq!(after["opening"]["phase"], "prompt");
                assert_eq!(after["fen"], view["fen"]);
                assert!(after["opening"]["feedback"].is_null());
                assert!(after["opening"]["assessment"].is_null());
                assert!(after["opening"].get("guide").is_none());
                assert_eq!(db.total_changes() - writes, 2, "exact run and receipt only");

                drop(db);
                let mut db = db::Database::open(&path)?;
                assert_eq!(issue(&mut db, now)?["opening"]["repertoire_nudge"], true);
                let reads = deny_unissued_branch_reads(&db);
                let writes = db.total_changes();
                assert_eq!(
                    review::opening_command_at(&mut db, command(&view, action)?, now)?,
                    receipt
                );
                assert_eq!(db.total_changes(), writes);
                assert_eq!(
                    reads.load(Ordering::Relaxed),
                    0,
                    "Replay attempted a branch read"
                );
                assert!(
                    review::opening_command_at(&mut db, command(&view, play(target))?, now)
                        .is_err()
                );
                let retry = if alternate == "g2g3" {
                    alternate
                } else {
                    target
                };
                let grade = review::opening_command_at(&mut db, command(after, play(retry))?, now)?;
                assert_eq!(
                    reads.load(Ordering::Relaxed),
                    0,
                    "Retry attempted a branch read"
                );
                assert_eq!(
                    grade["view"]["opening"]["feedback"]["rating"],
                    if retry == target { "Good" } else { "Again" }
                );
                // Accepted first guesses survive successful retries and
                // receipt replay without counting the second Play.
                let bound = opening_line::guess_high_water(&db)?;
                let (_, guesses) = opening_line::first_guesses(&db, 0, bound, "2000-01-01")?;
                let target_plays: Vec<_> = guesses.iter()
                    .filter(|g| g.expected == target)
                    .map(|g| g.played.as_str())
                    .collect();
                assert_eq!(target_plays, [alternate]);
                if alternate == "e2e3" {
                    assert_eq!(guesses[0].played, "d2d4");
                }
            } else {
                assert_eq!(
                    after["opening"]["feedback"]["rating"], "Again",
                    "{tested}, {alternate}"
                );
            }
        }
        Ok(())
    }
}
