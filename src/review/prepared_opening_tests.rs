use super::*;
use anyhow::Context;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use serde_json::{Value, json};

struct Italian {
    _directory: tempfile::TempDir,
    db: Connection,
    now: i64,
    day: String,
    c3: String,
    b4: String,
    ng5: String,
}

impl Italian {
    fn new(transposed: bool, b4_review: bool) -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let mut db = db::Database::init(&directory.path().join("italian-pass.sqlite3"))?;
        let short = chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Bc4 Bc5 4. c3 *")?.main;
        let continuation = chess::parse_gap_pgn(if transposed {
            "1. Nf3 Nc6 2. e4 e5 3. Bc4 Bc5 4. c3 Nf6 5. d4 exd4 6. b4 *"
        } else {
            "1. e4 e5 2. Nf3 Nc6 3. Bc4 Bc5 4. c3 Nf6 5. d4 exd4 6. b4 *"
        })?
        .main;
        assert_eq!(short.fen, continuation.fen);
        assert_eq!(
            chess::position_id(&chess::board_at(&short, 6)?),
            chess::position_id(&chess::board_at(&continuation, 6)?),
        );
        assert_eq!(continuation.moves.starts_with(&short.moves), !transposed);
        let save = |name: &str, route, start_at, parent| {
            crate::catalog::save_opening(
                &db,
                &crate::catalog::OpeningInput {
                    name: name.into(),
                    color: "white".into(),
                    route,
                    start_at,
                },
                parent,
            )
        };
        let short_line = save("Italian", short, 0, None)?;
        save(
            "Two Knights",
            chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Bc4 Nf6 4. Ng5 *")?.main,
            0,
            Some(&short_line),
        )?;
        let continuation_line = save("Italian continuation", continuation, 8, Some(&short_line))?;
        let card = |movement: &str| -> Result<String> {
            Ok(db.query_row(
                "SELECT id FROM active_cards WHERE kind='opening' AND answers=json_array(?1)",
                [movement],
                |row| row.get(0),
            )?)
        };
        let (c3, b4, ng5) = (card("c2c3")?, card("b2b4")?, card("f3g5")?);
        let memberships = |card: &str| -> Result<Vec<String>> {
            let mut query = db.prepare(
                "SELECT line FROM opening_reply_line r JOIN active_opening_routes o ON o.id=r.line WHERE card=?1 ORDER BY line",
            )?;
            let lines = query.query_map([card], |row| row.get(0))?;
            Ok(lines.collect::<rusqlite::Result<_>>()?)
        };
        assert_eq!(memberships(&c3)?, [short_line]);
        assert_eq!(memberships(&b4)?, [continuation_line]);

        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES('tactic','tactic','Daily tactic','white',?1,'daily-tactic',json_array('e2e4'))",
            [chess::fen(&chess::position("")?)],
        )?;
        let now = Utc::now().timestamp();
        // Use coherent memory for both due and contextual replies, so the
        // retained migration can recalculate dates without changing the
        // fixture's intended membership.
        let retention = crate::learning_store::retention(&db)?;
        let overdue_last = now - 7 * 86_400;
        let due = crate::learning::due_at(5.0, overdue_last, retention)?;
        let future = crate::learning::due_at(5.0, now, retention)?;
        db.execute(
            "INSERT INTO learning SELECT id,5,3,
             CASE WHEN id IN (?5,?6,?7,'tactic') THEN ?1 ELSE ?2 END,
             CASE WHEN id IN (?5,?6,?7,'tactic') THEN ?3 ELSE ?4 END
             FROM active_cards WHERE id<>?7 OR ?8",
            (overdue_last, now, due, future, &c3, &ng5, &b4, b4_review),
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, now)?;
        let day = daily_store::day_at(now)?;
        db.execute(
            "UPDATE daily_due SET ordinal=ordinal+100 WHERE kind='opening'",
            [],
        )?;
        db.execute("UPDATE daily_due SET ordinal=0 WHERE card_id=?1", [&c3])?;
        db.execute("UPDATE daily_due SET ordinal=1 WHERE card_id=?1", [&ng5])?;
        db.execute("UPDATE daily_due SET ordinal=2 WHERE card_id=?1", [&b4])?;
        db.execute(
            "UPDATE daily_day SET mix_balance=-2000000 WHERE day=?1",
            [&day],
        )?;
        db.execute("UPDATE study_order_state SET basis=NULL", [])?;
        daily_store::order::prepare_test(&mut db, now)?;
        Ok(Self {
            _directory: directory,
            db,
            now,
            day,
            c3,
            b4,
            ng5,
        })
    }

    fn order(&self) -> Result<Vec<String>> {
        let mut query = self.db.prepare(
            "SELECT e.card FROM study_order_state s JOIN study_order_entry e ON e.generation=s.head
             ORDER BY e.ordinal",
        )?;
        Ok(query
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    fn charged(&self) -> Result<i64> {
        Ok(self.db.query_row(
            "SELECT opening_charged FROM daily_day WHERE day=?1",
            [&self.day],
            |row| row.get(0),
        )?)
    }

    fn next(&mut self) -> Result<Value> {
        let view = next_at(
            &mut self.db,
            Next {
                after: None,
                dataset: None,
            },
            self.now,
        )?
        .context("expected prepared Study work")?;
        Ok(serde_json::to_value(view)?)
    }

    fn command(&mut self, view: &Value, action: Value) -> Result<Value> {
        opening_command_at(
            &mut self.db,
            serde_json::from_value(json!({
                "dataset": view["dataset"],
                "run": view["opening"]["run"],
                "revision": view["opening"]["revision"],
                "action": action,
            }))?,
            self.now,
        )
    }

    fn play(&mut self, view: &Value, role: &str, movement: &str) -> Result<Value> {
        assert_eq!(view["opening"]["role"], role, "{view}");
        self.command(view, json!({"kind":"play", "movement":movement}))
    }

    fn reach_c3(&mut self, mut view: Value) -> Result<Value> {
        for movement in ["e2e4", "g1f3", "f1c4"] {
            let accepted = self.play(&view, "recall", movement)?;
            assert!(accepted["view"]["opening"]["feedback"]["rating"].is_null());
            view = self.command(&accepted["view"], json!({"kind":"advance"}))?["view"].clone();
        }
        Ok(view)
    }
}

#[test]
fn prepared_pass_connects_due_and_new_before_the_intervening_tactic() -> Result<()> {
    let mut fixture = Italian::new(false, false)?;
    assert_eq!(
        fixture.order()?,
        [
            fixture.c3.as_str(),
            fixture.b4.as_str(),
            "tactic",
            fixture.ng5.as_str()
        ],
        "the background order must group the independently authored occurrences",
    );
    // Observe executed statements, including cached statements, during real Next.
    // The callback lives only for the synchronous call and is removed before
    // propagating its result.
    use rusqlite::ffi;
    use std::ffi::{CStr, c_void};
    unsafe extern "C" fn observe(
        _: u32, context: *mut c_void, _: *mut c_void, sql: *mut c_void,
    ) -> i32 {
        let sql = unsafe { CStr::from_ptr(sql.cast()) }.to_string_lossy();
        let counts = unsafe { &mut *context.cast::<(usize, usize)>() };
        if sql.contains("published.epoch") && sql.contains("answer_version") && sql.contains("fen") {
            counts.0 += 1;
        }
        if sql.contains("study_label") || sql.contains("issued_repertoire_label") {
            counts.1 += 1;
        }
        0
    }
    let mut counts = (0usize, 0usize);
    unsafe {
        ffi::sqlite3_trace_v2(fixture.db.handle(), ffi::SQLITE_TRACE_STMT as u32,
            Some(observe), (&mut counts as *mut (usize, usize)).cast());
    }
    let issued = fixture.next();
    unsafe {
        ffi::sqlite3_trace_v2(fixture.db.handle(), 0, None, std::ptr::null_mut());
    }
    let first = issued?;
    assert_eq!(counts, (2, 0), "only scheduled reply facts may be projected");
    let run = first["opening"]["run"].clone();
    assert_eq!(fixture.charged()?, 0);
    let c3 = fixture.reach_c3(first)?;
    let accepted = fixture.play(&c3, "scheduled", "c2c3")?;
    assert_eq!(accepted["view"]["opening"]["feedback"]["rating"], "Good");
    assert_eq!(fixture.charged()?, 0);
    let d4 = fixture.command(&accepted["view"], json!({"kind":"advance"}))?["view"].clone();
    assert_eq!(d4["opening"]["run"], run);
    let accepted = fixture.play(&d4, "recall", "d2d4")?;
    assert!(accepted["view"]["opening"]["feedback"]["rating"].is_null());
    assert_eq!(fixture.charged()?, 0);
    let b4 = fixture.command(&accepted["view"], json!({"kind":"advance"}))?["view"].clone();
    assert_eq!(b4["opening"]["run"], run);
    assert_eq!(b4["opening"]["guide"], "b2b4");
    assert_eq!(fixture.charged()?, 1);
    let accepted = fixture.play(&b4, "teach", "b2b4")?;
    assert_eq!(accepted["view"]["opening"]["feedback"]["rating"], "Good");
    assert_eq!(accepted["view"]["opening"]["phase"], "complete");
    let writes = fixture.db.total_changes();
    assert_eq!(fixture.play(&b4, "teach", "b2b4")?, accepted);
    assert_eq!(fixture.db.total_changes(), writes);
    assert_eq!(fixture.charged()?, 1);
    let grades = {
        let mut query = fixture
            .db
            .prepare("SELECT card_id FROM attempts WHERE result IS NOT NULL ORDER BY id")?;
        query
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    assert_eq!(grades, [fixture.c3.clone(), fixture.b4.clone()]);
    assert!(fixture.command(&accepted["view"], json!({"kind":"leave"}))?["view"].is_null());
    let tactic = fixture.next()?;
    assert_eq!(tactic["kind"], "tactic");
    assert_eq!(
        study_store::test_attempt_card(&fixture.db, tactic["attempt"].as_i64().unwrap())?,
        "tactic"
    );
    Ok(())
}

#[test]
fn transposed_saved_continuation_keeps_the_ordinary_queue_order() -> Result<()> {
    // A due b4 is ready in both cases. Only the exact prefix can join the pass.
    let mut exact = Italian::new(false, true)?;
    exact.db.execute("UPDATE study_order_state SET basis=NULL", [])?;
    exact.db.flush_prepared_statement_cache();
    let prefix_reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = prefix_reads.clone();
    exact.db.authorizer(Some(move |context: AuthContext<'_>| match context.action {
        AuthAction::Read {
            table_name: "opening_catalog_line",
            column_name: "drill_path" | "drill_root",
        } => {
            seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Authorization::Deny
        }
        _ => Authorization::Allow,
    }));
    let prepared = daily_store::order::prepare_test(&mut exact.db, exact.now);
    exact.db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    prepared?;
    assert_eq!(prefix_reads.load(std::sync::atomic::Ordering::Relaxed), 0);
    assert_eq!(
        exact.order()?,
        [
            exact.c3.as_str(),
            exact.b4.as_str(),
            "tactic",
            exact.ng5.as_str()
        ],
    );
    let mut fixture = Italian::new(true, true)?;
    assert_eq!(
        fixture.order()?,
        [
            fixture.c3.as_str(),
            "tactic",
            fixture.ng5.as_str(),
            fixture.b4.as_str()
        ],
    );
    let first = fixture.next()?;
    let c3 = fixture.reach_c3(first)?;
    let accepted = fixture.play(&c3, "scheduled", "c2c3")?;
    assert_eq!(accepted["view"]["opening"]["phase"], "complete");
    assert_eq!(fixture.charged()?, 0);
    assert!(fixture.command(&accepted["view"], json!({"kind":"leave"}))?["view"].is_null());
    assert_eq!(fixture.next()?["kind"], "tactic");
    Ok(())
}

#[test]
fn prepared_next_needs_neither_route_membership_nor_per_ply_catalog_reads() -> Result<()> {
    let mut fixture = Italian::new(false, false)?;
    fixture.db.flush_prepared_statement_cache();
    fixture
        .db
        .authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name: "opening_reply_line",
                ..
            } => Authorization::Deny,
            AuthAction::Read { .. } if context.accessor == Some("active_opening_position") => {
                Authorization::Deny
            }
            AuthAction::Read {
                table_name: "opening_catalog_line" | "opening_catalog_head"
                    | "opening_catalog_reply",
                ..
            } if context.accessor.is_none() => Authorization::Deny,
            AuthAction::Read { table_name: "openings", column_name }
                if context.accessor.is_none() && !matches!(column_name, "id" | "canonical_route") => Authorization::Deny,
            AuthAction::Read { table_name: "cards", column_name: "answers" }
                if context.accessor.is_none() => Authorization::Deny,
            AuthAction::Read { table_name: "learning", column_name } if column_name != "card_id" => {
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }));
    // Prove the guard also catches a direct replacement for the retired
    // per-position Catalog lookup.
    let direct = fixture.db.query_row(
        "SELECT c.answers FROM opening_catalog_reply m JOIN cards c ON c.id=m.card
         WHERE m.position=(SELECT position_id FROM cards WHERE id=?1)",
        [&fixture.c3],
        |row| row.get::<_, String>(0),
    );
    assert!(matches!(direct, Err(error)
        if error.sqlite_error_code() == Some(rusqlite::ErrorCode::AuthorizationForStatementDenied)));
    let issued = fixture.next();
    fixture
        .db
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    let issued = issued?;
    assert_eq!(issued["opening"]["role"], "recall");
    assert_eq!(fixture.charged()?, 0);
    Ok(())
}

#[test]
fn retained_source_validation_does_constant_work_across_historical_membership() -> Result<()> {
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering::Relaxed}};
    let mut fixture = Italian::new(false, false)?;
    let issued = fixture.next()?;
    let (repertoire, color, generation, line, version): (String, String, i64, String, String) =
        fixture.db.query_row(
            "SELECT h.repertoire,h.color,h.generation,json_extract(r.exercise,'$.source[0]'),
                json_extract(r.exercise,'$.source[1]')
             FROM opening_session_run r CROSS JOIN opening_catalog_head h
             WHERE r.id=?1 AND (h.repertoire,h.color)=
                (json_extract(r.exercise,'$.repertoire'),json_extract(r.exercise,'$.color'))",
            [issued["opening"]["run"].as_i64().context("run")?],
            |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?)),
        )?;
    let measure = |fixture: &mut Italian| -> Result<usize> {
        let steps = Arc::new(AtomicUsize::new(0));
        let count = steps.clone();
        fixture.db.progress_handler(1, Some(move || { count.fetch_add(1, Relaxed); false }));
        let read = fixture.next();
        fixture.db.progress_handler(0, None::<fn() -> bool>);
        assert_eq!(read?["opening"]["run"], issued["opening"]["run"]);
        Ok(steps.load(Relaxed))
    };
    let exact = |db: &Connection| -> Result<usize> {
        let count = Arc::new(AtomicUsize::new(0));
        let measured = count.clone();
        db.progress_handler(1, Some(move || { measured.fetch_add(1, Relaxed); false }));
        let result = crate::opening_catalog::daily_reads::exact_route(
            db, &repertoire, &color, &line, crate::catalog::MAX_PUBLISHED_ROUTE_BYTES);
        db.progress_handler(0, None::<fn() -> bool>);
        let raw = result?.context("exact current membership")?.route.context("route payload")?;
        assert_eq!(chess::id(&[&raw]), version);
        Ok(count.load(Relaxed))
    };
    let first = measure(&mut fixture)?;
    let exact_first = exact(&fixture.db)?;
    fixture.db.execute(
        "WITH RECURSIVE n(i) AS (VALUES(1000) UNION ALL SELECT i+1 FROM n WHERE i<2999)
         INSERT INTO opening_catalog_line
         SELECT m.repertoire,m.color,m.generation+n.i,m.line,m.drill_root,m.drill_path
         FROM opening_catalog_line m CROSS JOIN n
         WHERE (m.repertoire,m.color,m.generation,m.line)=(?1,?2,?3,?4)",
        (&repertoire,&color,generation,&line),
    )?;
    let new_generation = generation + 3000;
    fixture.db.execute(
        "INSERT INTO opening_catalog_line
         SELECT repertoire,color,?4,line,drill_root,drill_path FROM opening_catalog_line
         WHERE (repertoire,color,generation)=(?1,?2,?3)",
        (&repertoire,&color,generation,new_generation),
    )?;
    fixture.db.execute(
        "INSERT INTO opening_catalog_reply
         SELECT repertoire,color,?4,card,position,quarantined,epoch,context,title
         FROM opening_catalog_reply WHERE (repertoire,color,generation)=(?1,?2,?3)",
        (&repertoire,&color,generation,new_generation),
    )?;
    fixture.db.execute(
        "UPDATE opening_catalog_head SET generation=?4 WHERE (repertoire,color,generation)=(?1,?2,?3)",
        (&repertoire,&color,generation,new_generation),
    )?;
    let after = measure(&mut fixture)?;
    let exact_after = exact(&fixture.db)?;
    assert!(after <= first + 32, "retained Study work grew from {first} to {after}");
    assert!(exact_after <= exact_first + 32, "exact route work grew from {exact_first} to {exact_after}");
    let count = Arc::new(AtomicUsize::new(0));
    let measured = count.clone();
    fixture.db.progress_handler(1, Some(move || { measured.fetch_add(1, Relaxed); false }));
    let old: String = fixture.db.query_row(
        "SELECT route FROM active_opening_routes WHERE id=?1", [&line], |row| row.get(0))?;
    fixture.db.progress_handler(0, None::<fn() -> bool>);
    assert_eq!(chess::id(&[&old]), version);
    assert!(count.load(Relaxed) > exact_after + 1000, "historical growth probe must detect the original lookup");
    Ok(())
}

#[test]
fn compatible_queue_refill_keeps_issued_pass_successor() -> Result<()> {
    let mut fixture = Italian::new(false, false)?;
    let first = fixture.next()?;
    let run = first["opening"]["run"].clone();
    let c3 = fixture.reach_c3(first)?;
    let c3_receipt = fixture.play(&c3, "scheduled", "c2c3")?;
    assert_eq!(c3_receipt["view"]["opening"]["phase"], "accepted");

    // An unexhausted window below the refill watermark uses the ordinary
    // preparation path while this pass still owns its next addressed member.
    let head = |db: &Connection| -> Result<(i64, String)> {
        Ok(db.query_row(
            "SELECT s.head,e.card FROM study_order_state s JOIN study_order_entry e
             ON (e.generation,e.ordinal)=(s.head,s.cursor) AND s.basis=s.revision",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    };
    let (before, card) = head(&fixture.db)?;
    assert_eq!(card, fixture.b4);
    fixture
        .db
        .execute("UPDATE study_order_state SET complete=0", [])?;
    daily_store::order::prepare_test(&mut fixture.db, fixture.now)?;
    let (after, card) = head(&fixture.db)?;
    assert_ne!(after, before);
    assert_eq!(card, fixture.b4);

    let writes = fixture.db.total_changes();
    assert_eq!(fixture.play(&c3, "scheduled", "c2c3")?, c3_receipt);
    assert_eq!(fixture.db.total_changes(), writes);
    let d4 = fixture.command(&c3_receipt["view"], json!({"kind":"advance"}))?["view"].clone();
    let d4_receipt = fixture.play(&d4, "recall", "d2d4")?;
    let b4 = fixture.command(&d4_receipt["view"], json!({"kind":"advance"}))?["view"].clone();
    assert_eq!(b4["opening"]["run"], run);
    assert_eq!(b4["opening"]["guide"], "b2b4");
    assert_eq!(fixture.charged()?, 1);
    Ok(())
}

#[test]
fn schema_88_opening_pass_migrates_with_its_active_run_and_receipt() -> Result<()> {
    let mut fixture = Italian::new(false, false)?;
    let future = crate::learning::due_at(5.0, fixture.now,
        crate::learning_store::retention(&fixture.db)?)?;
    fixture.db.execute(
        "UPDATE learning SET last_at=?1,due_at=?2 WHERE card_id IN ('tactic',?3)",
        (fixture.now, future, &fixture.ng5),
    )?;
    daily_store::prepare_test_day(&mut fixture.db, fixture.now)?;
    assert_eq!(fixture.order()?, [fixture.c3.as_str(), fixture.b4.as_str()]);
    let first = fixture.next()?;
    let run = first["opening"]["run"].clone();
    let c3 = fixture.reach_c3(first)?;
    let receipt = fixture.play(&c3, "scheduled", "c2c3")?;
    assert_eq!(receipt["view"]["opening"]["phase"], "accepted");
    let retained = fixture.next()?;
    let old_generation: i64 = fixture.db.query_row(
        "SELECT head FROM study_order_state WHERE singleton=1 AND basis=revision",
        [],
        |row| row.get(0),
    )?;

    // Restore the predecessor exercise shape and storage before migration.
    // The accepted command receipt already has the predecessor wire shape.
    let path = fixture._directory.path().join("italian-pass.sqlite3");
    assert_eq!(fixture.db.execute(
        "UPDATE opening_session_run SET exercise=json_remove(exercise,'$.first_ply','$.source_epoch') WHERE id=?1",
        [run.as_i64().context("run id")?],
    )?, 1);
    db::Database::remove_opening_retry_fixture(&fixture.db)?;
    db::Database::remove_game_puzzle_fixture(&fixture.db)?;
    db::Database::remove_daily_queue_preferences_fixture(&fixture.db)?;
    fixture.db.execute_batch(
        "ALTER TABLE study_order_entry DROP COLUMN opening_singleton;
         ALTER TABLE study_order_entry DROP COLUMN opening_prepared;
         ALTER TABLE queue_opening_pass DROP COLUMN opening_prepared;
         ALTER TABLE simple_game_tactic_work DROP COLUMN exchange_variations;
             ALTER TABLE simple_game_tactic_work DROP COLUMN exchange_step;
             ALTER TABLE simple_game_tactic_work DROP COLUMN exchange_progress;
         DROP TABLE game_review_exercise;
             DROP TABLE game_tactic_demonstrations;
             DROP TABLE game_tactic_reconciliation;
             DROP TABLE archived_review_only_game_tactics;
             DROP TABLE archived_game_puzzle_membership;
             DROP TABLE game_material_mate_facts;
         DROP TABLE catalog_game_material_verdicts;
         DROP TABLE game_material_review_verdicts;
         DROP TABLE game_material_mate_withdrawals;
         PRAGMA user_version=88;",
    )?;
    drop(fixture.db);
    db::Database::migrate_games(&path)?;
    fixture.db = db::Database::init(&path)?;
    assert!(
        matches!(daily_store::order::head(&fixture.db, &fixture.day), Err(err) if err.is::<Preparing>())
    );
    let writes = fixture.db.total_changes();
    assert_eq!(fixture.next()?, retained);
    assert_eq!(fixture.play(&c3, "scheduled", "c2c3")?, receipt);
    assert_eq!(fixture.db.total_changes(), writes);
    assert_eq!(fixture.charged()?, 0);

    daily_store::prepare_test_day(&mut fixture.db, fixture.now)?;
    let head =
        daily_store::order::head(&fixture.db, &fixture.day)?.context("rebuilt opening head")?;
    assert_ne!(head.generation, old_generation);
    assert_eq!(head.card, fixture.b4);
    let d4 = fixture.command(&receipt["view"], json!({"kind":"advance"}))?["view"].clone();
    let d4_receipt = fixture.play(&d4, "recall", "d2d4")?;
    let b4 = fixture.command(&d4_receipt["view"], json!({"kind":"advance"}))?["view"].clone();
    assert_eq!(b4["opening"]["run"], run);
    assert_eq!(b4["opening"]["guide"], "b2b4");
    assert_eq!(fixture.charged()?, 1);
    Ok(())
}

#[test]
fn malformed_prepared_opening_recovers_without_charging_unissued_work() -> Result<()> {
    for valid_singleton in [true, false] {
        let mut fixture = Italian::new(false, false)?;
        let poisoned = fixture.db.execute(
            "UPDATE study_order_entry SET opening_prepared='{}',
                opening_singleton=CASE WHEN ?1 THEN opening_singleton ELSE '{}' END
             WHERE (generation,ordinal)=(SELECT head,cursor FROM study_order_state)
                AND opening_singleton IS NOT NULL",
            [valid_singleton],
        )?;
        assert_eq!(poisoned, 1);
        if valid_singleton {
            let opening = fixture.next()?;
            assert_eq!(opening["opening"]["prompts"], 4);
        } else {
            assert!(matches!(fixture.next(), Err(error) if error.is::<Preparing>()));
            let (fenced, cursor, leases): (bool, i64, i64) = fixture.db.query_row(
                "SELECT basis IS NULL,cursor,(SELECT count(*) FROM queue_issued) FROM study_order_state",
                [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            assert_eq!((fenced, cursor, leases), (true, 0, 0));
            let writes = fixture.db.total_changes();
            assert!(matches!(fixture.next(), Err(error) if error.is::<Preparing>()));
            assert_eq!(fixture.db.total_changes(), writes);
            assert_eq!(fixture.charged()?, 0);
            daily_store::order::prepare_test(&mut fixture.db, fixture.now)?;
            assert_eq!(fixture.next()?["opening"]["prompts"], 6);
        }
        assert_eq!(fixture.charged()?, 0);
        let (count, card): (i64, String) = fixture.db.query_row(
            "SELECT count(*),min(card_id) FROM queue_issued",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!((count, card), (1, fixture.c3));
    }
    Ok(())
}

#[test]
fn retained_pending_successor_waits_for_current_order_then_issues_exact_member() -> Result<()> {
    let mut fixture = Italian::new(false, true)?;
    let first = fixture.next()?;
    let run = first["opening"]["run"].clone();
    let c3 = fixture.reach_c3(first)?;
    let accepted = fixture.play(&c3, "scheduled", "c2c3")?;
    // Restore the retained representation of an interrupted, spaced pending
    // successor. Its target content and schedule identity remain unchanged.
    fixture.db.execute(
        "INSERT INTO queue_pending(card_id,kind,availability,available_after,accepted_at)
         SELECT card_id,kind,availability_version,0,?2 FROM prepared_queue WHERE card_id=?1",
        (&fixture.b4,fixture.now),
    )?;
    fixture.db.execute(
        "UPDATE queue_opening_pass SET plan=json_set(plan,'$.members[1].pending_after',0,
             '$.members[1].pending_accepted_at',?1) WHERE singleton=1",
        [fixture.now],
    )?;
    let d4 = fixture.command(&accepted["view"], json!({"kind":"advance"}))?["view"].clone();
    let accepted = fixture.play(&d4, "recall", "d2d4")?;
    let action = json!({"kind":"advance"});
    assert!(matches!(fixture.command(&accepted["view"], action.clone()),
        Err(error) if error.is::<Preparing>()));
    daily_store::prepare_test_day(&mut fixture.db, fixture.now)?;
    let b4 = fixture.command(&accepted["view"], action)?["view"].clone();
    assert_eq!(b4["opening"]["run"], run);
    assert_eq!(b4["opening"]["role"], "scheduled");
    assert_eq!(fixture.db.query_row("SELECT card_id FROM queue_issued WHERE kind='opening'",
        [], |r| r.get::<_,String>(0))?, fixture.b4);
    Ok(())
}

#[test]
fn retired_game_offer_does_not_end_independent_retained_review_pass() -> Result<()> {
    obsolete_game_offer(false)
}

#[test]
fn stale_game_reply_does_not_end_independent_retained_review_pass() -> Result<()> {
    obsolete_game_offer(true)
}

fn obsolete_game_offer(stale_reply: bool) -> Result<()> {
    use crate::{catalog, daily_store::{game_openings, order}, opening_catalog};
    let mut fixture = Italian::new(false, true)?;
    let first = fixture.next()?;
    let run = first["opening"]["run"].clone();
    let c3 = fixture.reach_c3(first)?;
    let accepted = fixture.play(&c3, "scheduled", "c2c3")?;
    let (line, repertoire, raw): (String, String, String) = fixture.db.query_row(
        "SELECT o.id,o.repertoire_id,o.route FROM opening_reply_line r
         JOIN active_opening_routes o ON o.id=r.line WHERE r.card=?1",
        [&fixture.ng5], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
    )?;
    let mut alternative: chess::Route = serde_json::from_str(&raw)?;
    alternative.moves.extend(["d7d5".into(), "e4d5".into()]);
    catalog::save_opening(&fixture.db, &catalog::OpeningInput {
        name: "Independent continuing Two Knights".into(), color: "white".into(),
        route: alternative, start_at: 0,
    }, Some(&repertoire))?;
    let route: chess::Route = serde_json::from_str(&raw)?;
    let epoch = opening_catalog::reply_epoch(&fixture.db, &fixture.ng5)?.context("game epoch")?;
    game_openings::accept(&fixture.db, &fixture.ng5, epoch, &opening_catalog::MissRoute {
        line: line.clone(), root: chess::position_id(&chess::board_at(&route, 0)?), moves: route.moves,
    })?;
    while !queue_store::seed_batch(&mut fixture.db)? {}
    daily_store::prepare_test_day(&mut fixture.db, fixture.now)?;
    let game = order::head(&fixture.db, &fixture.day)?.context("published game priority")?;
    assert_eq!(game.ordinal, order::GAME_ORDINAL);
    let pass: daily_store::opening_pass::Pass = serde_json::from_str(game.opening_pass.as_deref().context("game pass")?)?;
    assert_eq!(pass.line, line);
    let member = &pass.members[0];
    if stale_reply {
        let (prepared, _) = order::opening_content(&fixture.db, &game, false)?;
        let mut payload = daily_store::opening_pass::Payload::decode(
            game.opening_pass.as_deref().context("Game plan")?, &prepared,
        ).context("Game prepared content")?;
        let reply = payload.prepared.steps.iter_mut().find(|step| step.ply == member.ply)
            .and_then(|step| step.reply.as_mut()).context("Game reply")?;
        reply.version.push_str("-obsolete");
        let (plan, prepared) = payload.encode()?;
        fixture.db.execute(
            "UPDATE study_order_entry SET opening_pass=?3,opening_prepared=?4 WHERE (generation,ordinal)=(?1,?2)",
            (game.generation,game.ordinal,plan,prepared),
        )?;
    } else {
        opening_catalog::archive_line(&fixture.db, &line)?;
    }
    assert!(game_openings::current(&fixture.db, &fixture.day, member, member.game.as_ref().context("game work")?)?,
        "the shared first reply remains currently eligible");
    let d4 = fixture.command(&accepted["view"], json!({"kind":"advance"}))?["view"].clone();
    let accepted = fixture.play(&d4, "recall", "d2d4")?;
    let b4 = fixture.command(&accepted["view"], json!({"kind":"advance"}))?["view"].clone();
    assert_eq!(b4["opening"]["run"], run);
    assert_eq!(b4["opening"]["role"], "scheduled");
    assert_eq!(b4["opening"]["phase"], "prompt");
    Ok(())
}

#[test]
fn discarded_game_offer_stays_removed_during_ordinary_group_hydration_recovery() -> Result<()> {
    use crate::{daily_store::{game_openings, order}, opening_catalog};
    let mut fixture = Italian::new(false, false)?;
    let ordinary = order::head(&fixture.db, &fixture.day)?.context("ordinary group")?;
    assert_eq!(ordinary.card, fixture.c3);
    let (line, route): (String, String) = fixture.db.query_row(
        "SELECT o.id,o.route FROM opening_reply_line r JOIN active_opening_routes o ON o.id=r.line
         WHERE r.card=?1",
        [&fixture.ng5], |row| Ok((row.get(0)?,row.get(1)?)),
    )?;
    let route: chess::Route = serde_json::from_str(&route)?;
    let epoch = opening_catalog::reply_epoch(&fixture.db, &fixture.ng5)?.context("game reply epoch")?;
    let (goal, _) = game_openings::accept(&fixture.db, &fixture.ng5, epoch, &opening_catalog::MissRoute {
        line, root: chess::position_id(&chess::board_at(&route,0)?), moves: route.moves,
    })?;
    game_openings::prepare_test(&mut fixture.db, fixture.now)?;
    let game = order::head(&fixture.db, &fixture.day)?.context("published Game offer")?;
    assert_eq!(game.ordinal, order::GAME_ORDINAL);
    fixture.db.execute(
        "UPDATE study_order_entry SET opening_prepared='{}' WHERE (generation,ordinal)=(?1,?2)",
        (game.generation,game.ordinal),
    )?;
    let (prepared, _) = order::opening_content(&fixture.db, &ordinary, false)?;
    let mut payload = daily_store::opening_pass::Payload::decode(
        ordinary.opening_pass.as_deref().context("ordinary plan")?, &prepared,
    ).context("ordinary prepared group")?;
    assert_eq!(payload.pass.members.len(), 2);
    let suffix = payload.pass.members[1].ply;
    let reply = payload.prepared.steps.iter_mut().find(|step| step.ply == suffix)
        .and_then(|step| step.reply.as_mut()).context("suffix reply")?;
    reply.epoch += 1;
    let (plan, prepared) = payload.encode()?;
    fixture.db.execute(
        "UPDATE study_order_entry SET opening_pass=?3,opening_prepared=?4 WHERE (generation,ordinal)=(?1,?2)",
        (ordinary.generation,ordinary.ordinal,plan,prepared),
    )?;
    let active = fixture.next()?;
    assert_eq!(active["opening"]["prompts"], 4);
    assert!(!fixture.db.query_row(
        "SELECT EXISTS(SELECT 1 FROM study_order_entry WHERE (generation,ordinal)=(?1,?2))",
        (game.generation,game.ordinal), |row| row.get::<_,bool>(0),
    )?);
    assert_eq!(fixture.db.query_row("SELECT card_id FROM queue_issued", [], |r| r.get::<_,String>(0))?, fixture.c3);
    assert!(fixture.db.query_row("SELECT EXISTS(SELECT 1 FROM opening_game_goals WHERE id=?1)",
        [goal], |r| r.get::<_,bool>(0))?);
    assert_eq!(fixture.charged()?, 0);
    Ok(())
}

#[test]
fn malformed_prepared_game_offer_yields_to_the_ordinary_tactic() -> Result<()> {
    rejected_game_offer(false)
}

#[test]
fn unusable_grouped_game_singleton_yields_to_the_ordinary_tactic() -> Result<()> {
    rejected_game_offer(true)
}

fn rejected_game_offer(grouped: bool) -> Result<()> {
    use crate::{
        daily_store::{game_openings, order},
        opening_catalog,
    };

    let mut fixture = Italian::new(false, false)?;
    fixture
        .db
        .execute("UPDATE queue_state SET last_kind='opening'", [])?;
    fixture
        .db
        .execute("UPDATE study_order_state SET basis=NULL", [])?;
    order::prepare_test(&mut fixture.db, fixture.now)?;
    let ordinary = order::head(&fixture.db, &fixture.day)?.context("ordinary tactic head")?;
    assert_eq!(ordinary.card, "tactic");

    let target = if grouped { &fixture.b4 } else { &fixture.ng5 };
    let (line, route): (String, String) = fixture.db.query_row(
        "SELECT o.id,o.route FROM opening_reply_line r JOIN active_opening_routes o ON o.id=r.line
         WHERE r.card=?1",
        [target],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let route: chess::Route = serde_json::from_str(&route)?;
    let goal = opening_catalog::MissRoute {
        line,
        root: chess::position_id(&chess::board_at(&route, 0)?),
        moves: route.moves,
    };
    let epoch =
        opening_catalog::reply_epoch(&fixture.db, target)?.context("game reply epoch")?;
    let (goal, created) = game_openings::accept(&fixture.db, target, epoch, &goal)?;
    assert!(created);
    game_openings::prepare_test(&mut fixture.db, fixture.now)?;
    let game = order::head(&fixture.db, &fixture.day)?.context("Game opening head")?;
    assert_eq!(
        (game.generation, game.ordinal),
        (ordinary.generation, order::GAME_ORDINAL)
    );
    if grouped {
        let (prepared, _) = order::opening_content(&fixture.db, &game, false)?;
        let mut payload = daily_store::opening_pass::Payload::decode(
            game.opening_pass.as_deref().context("game plan")?, &prepared,
        ).context("verified game payload")?;
        assert!(payload.pass.members.len() > 1);
        let first = payload.pass.members[0].ply;
        let reply = payload.prepared.steps.iter_mut().find(|step| step.ply == first)
            .and_then(|step| step.reply.as_mut()).context("first target reply")?;
        reply.epoch += 1;
        let (plan, prepared) = payload.encode()?;
        fixture.db.execute(
            "UPDATE study_order_entry SET opening_pass=?3,opening_prepared=?4 WHERE (generation,ordinal)=(?1,?2)",
            (game.generation, game.ordinal, plan, prepared),
        )?;
    } else {
        fixture.db.execute(
            "UPDATE study_order_entry SET opening_prepared='{}' WHERE (generation,ordinal)=(?1,?2)",
            (game.generation, game.ordinal),
        )?;
    }

    let tactic = fixture.next()?;
    assert_eq!(tactic["kind"], "tactic");
    assert_eq!(
        study_store::test_attempt_card(&fixture.db, tactic["attempt"].as_i64().unwrap())?,
        "tactic"
    );
    let (attempts, game_offer, game_lease, goal_retained): (i64, bool, bool, bool) =
        fixture.db.query_row(
            "SELECT (SELECT count(*) FROM attempts),
            EXISTS(SELECT 1 FROM study_order_entry WHERE (generation,ordinal)=(?1,?2)),
            EXISTS(SELECT 1 FROM opening_game_lease),
            EXISTS(SELECT 1 FROM opening_game_goals WHERE id=?3)",
            (game.generation, game.ordinal, goal),
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
    assert_eq!(
        (attempts, game_offer, game_lease, goal_retained),
        (1, false, false, true)
    );
    assert_eq!(fixture.charged()?, 0);
    Ok(())
}

#[test]
fn malformed_queue_only_opening_lease_returns_to_pending() -> Result<()> {
    let mut fixture = Italian::new(false, false)?;
    let tx = fixture.db.transaction()?;
    let lease = queue_store::select(&tx, fixture.now)?.context("Queue-only opening lease")?;
    assert_eq!(lease.card, fixture.c3);
    tx.commit()?;
    fixture.db.execute(
        "UPDATE queue_opening_pass SET opening_prepared='{}' WHERE work=?1",
        [lease.work],
    )?;
    assert!(matches!(fixture.next(), Err(error) if error.is::<Preparing>()));
    let (pending, attempts, leases, selected): (bool, i64, i64, i64) = fixture.db.query_row(
        "SELECT EXISTS(SELECT 1 FROM queue_pending WHERE card_id=?1),
            (SELECT count(*) FROM attempts),(SELECT count(*) FROM queue_issued),
            (SELECT selected FROM queue_state)",
        [&fixture.c3],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    assert_eq!((pending, attempts, leases, selected), (true, 0, 0, 1));
    assert_eq!(fixture.charged()?, 0);
    Ok(())
}

#[test]
fn malformed_retained_queue_pass_preserves_the_active_study_receipt() -> Result<()> {
    let mut fixture = Italian::new(false, false)?;
    let first = fixture.next()?;
    let c3 = fixture.reach_c3(first)?;
    let receipt = fixture.play(&c3, "scheduled", "c2c3")?;
    let retained = fixture.next()?;
    fixture.db.execute(
        "UPDATE queue_opening_pass SET plan='{}',opening_prepared='{}' WHERE singleton=1",
        [],
    )?;
    let writes = fixture.db.total_changes();
    assert_eq!(fixture.next()?, retained);
    assert_eq!(fixture.play(&c3, "scheduled", "c2c3")?, receipt);
    assert_eq!(fixture.db.total_changes(), writes);

    let d4 = fixture.command(&receipt["view"], json!({"kind":"advance"}))?["view"].clone();
    let d4_receipt = fixture.play(&d4, "recall", "d2d4")?;
    let ended = fixture.command(&d4_receipt["view"], json!({"kind":"advance"}))?;
    assert_eq!(ended["view"]["opening"]["phase"], "changed");
    assert_eq!(fixture.charged()?, 0);
    assert_eq!(fixture.play(&c3, "scheduled", "c2c3")?, receipt);
    Ok(())
}

#[test]
fn stale_queue_only_opening_lease_recovers_the_exact_work() -> Result<()> {
    let mut fixture = Italian::new(false, false)?;
    let tx = fixture.db.transaction()?;
    let lease = queue_store::select(&tx, fixture.now)?.context("Queue-only opening lease")?;
    assert_eq!(lease.card, fixture.c3);
    assert_eq!(lease.opening_pass.as_ref().unwrap().targets.len(), 2);
    let availability: i64 = tx.query_row(
        "SELECT availability FROM queue_issued WHERE work=?1",
        [lease.work],
        |row| row.get(0),
    )?;
    tx.commit()?;
    let head = daily_store::order::head(&fixture.db, &fixture.day)?
        .context("later prepared member")?;
    assert_eq!(head.card, fixture.b4);
    fixture.db.execute(
        "UPDATE queue_opening_pass SET plan=json_set(plan,'$.version','old-route-version')
         WHERE work=?1",
        [lease.work],
    )?;

    assert!(matches!(fixture.next(), Err(error) if error.is::<Preparing>()));
    let pending: (i64, i64) = fixture.db.query_row(
        "SELECT availability,available_after FROM queue_pending WHERE card_id=?1",
        [&fixture.c3],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(pending, (availability, 2));
    let (attempts, leases, passes, selected): (i64, i64, i64, i64) = fixture.db.query_row(
        "SELECT (SELECT count(*) FROM attempts),(SELECT count(*) FROM queue_issued),
            (SELECT count(*) FROM queue_opening_pass),(SELECT selected FROM queue_state)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    assert_eq!((attempts, leases, passes, selected), (0, 0, 0, 1));
    assert_eq!(fixture.charged()?, 0);
    let writes = fixture.db.total_changes();
    assert!(matches!(fixture.next(), Err(error) if error.is::<Preparing>()));
    assert_eq!(fixture.db.total_changes(), writes);
    daily_store::order::prepare_test(&mut fixture.db, fixture.now)?;
    assert_eq!(fixture.next()?["kind"], "tactic");
    Ok(())
}

#[test]
fn tampered_prepared_board_recovers_before_opening_issuance() -> Result<()> {
    // Both poisoned positions are contextual rather than scheduled targets.
    for (step, fallback) in [(0, true), (4, false)] {
        let mut fixture = Italian::new(false, false)?;
        let path = format!("$.steps[{step}].fen");
        let altered = fixture.db.execute(
            "UPDATE study_order_entry SET opening_prepared=json_set(opening_prepared,?1,'invalid'),
                opening_singleton=CASE WHEN ?2 THEN opening_singleton END
             WHERE (generation,ordinal)=(SELECT head,cursor FROM study_order_state)
               AND opening_singleton IS NOT NULL
               AND json_type(opening_prepared,?1)='text'",
            (&path, fallback),
        )?;
        assert_eq!(altered, 1);
        if fallback {
            let first = fixture.next()?;
            assert_eq!(first["opening"]["prompts"], 4);
            let c3 = fixture.reach_c3(first)?;
            let receipt = fixture.play(&c3, "scheduled", "c2c3")?;
            assert_eq!(receipt["view"]["opening"]["phase"], "complete");
        } else {
            assert!(matches!(fixture.next(), Err(error) if error.is::<Preparing>()));
            let (fenced, cursor, attempts, leases): (bool, i64, i64, i64) =
                fixture.db.query_row(
                    "SELECT basis IS NULL,cursor,(SELECT count(*) FROM attempts),
                        (SELECT count(*) FROM queue_issued) FROM study_order_state",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )?;
            assert_eq!((fenced, cursor, attempts, leases), (true, 0, 0, 0));
            assert_eq!(fixture.charged()?, 0);
            daily_store::order::prepare_test(&mut fixture.db, fixture.now)?;
            assert_eq!(fixture.next()?["opening"]["prompts"], 6);
        }
        assert_eq!(fixture.charged()?, 0);
    }
    Ok(())
}
