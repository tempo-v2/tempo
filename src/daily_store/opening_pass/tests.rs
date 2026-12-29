use super::*;
use crate::{daily_store, queue_store, review, study};
use anyhow::Context;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use serde_json::json;
use std::{cell::Cell, time::Duration};

#[test]
fn retry_on_an_authored_prelude_requires_a_current_exact_prefix() -> Result<()> {
    let files = tempfile::tempdir()?;
    let mut db = crate::db::Database::init(&files.path().join("prelude-retry.sqlite3"))?;
    let now = chrono::Utc::now().timestamp();
    let author = |pgn: &str, start_at, repertoire: Option<&str>| -> Result<String> {
        catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Prelude retry proof".into(),
                color: "white".into(),
                route: chess::parse_gap_pgn(pgn)?.main,
                start_at,
            },
            repertoire,
        )
    };
    let root = author("1. Nf3 Nf6 2. g3 g6 3. Bg2 *", 0, None)?;
    let line = author("1. Nf3 Nf6 2. g3 g6 3. Bg2 Bg7 4. O-O *", 6, Some(&root))?;
    author("1. g3 g6 2. Nf3 Nf6 3. Bg2 Bg7 4. O-O *", 4, Some(&root))?;
    let raw: String = db.query_row("SELECT route FROM active_opening_routes WHERE id=?1", [&line], |r| r.get(0))?;
    let route: chess::Route = serde_json::from_str(&raw)?;
    let position = chess::position_id(&chess::board_at(&route,4)?);
    let (card, version, epoch): (String, String, i64) = db.query_row(
        "SELECT a.id,a.answer_version,r.epoch FROM active_opening_position a
             JOIN current_opening_catalog_reply r ON r.card=a.id WHERE a.position_id=?1",
        [&position], |result| Ok((result.get(0)?,result.get(1)?,result.get(2)?)),
    )?;
    db.execute(
        "INSERT INTO learning VALUES(?1,5,3,?2,?2)", (&card, now - 86_400),
    )?;
    db.execute("INSERT INTO attempts(card_id) VALUES(?1)", [&card])?;
    let assessment = db.last_insert_rowid();
    let exact = opening_retry::Address { route_epoch: crate::opening_catalog::line_epoch(&db,&line)?.unwrap(), line, version: chess::id(&[&raw]), ply: 4 };
    opening_retry::record(&db, &exact, &card, &version, epoch, assessment, None, 0)?;
    let required: i64 = db.query_row(
        "SELECT required_completions FROM opening_route_miss WHERE assessment=?1",
        [assessment], |r| r.get(0),
    )?;
    for index in 0..required {
        opening_retry::completed(&db, &format!("other-{index}"))?;
    }
    while !queue_store::seed_batch(&mut db)? {}
    daily_store::prepare_test_day(&mut db, now)?;
    let (availability, schedule) = db.query_row(
        "SELECT availability_version,schedule_version FROM prepared_queue WHERE card_id=?1",
        [&card], |r| Ok((r.get(0)?,r.get(1)?)),
    )?;
    let entry = Entry {
        card, kind: "opening".into(), availability, schedule, affects_kind_order: true,
        balance: None, pending_after: None, pending_accepted_at: None, obligation: None,
        opening_retry: Some(assessment), generation: 0, ordinal: 0,
        opening_pass: None, opening_prepared: None, opening_singleton: None,
    };
    let day = daily_store::day(&db, &daily_store::day_at(now)?)?.context("prepared day")?;
    let prepare = |db: &Connection| {
        crate::daily_plan::complete_inline(prepare_one(
            db, &day, None, &entry, &mut daily_store::CAPTURE_BYTES.clone(),
            Instant::now() + Duration::from_secs(2), &daily_store::Quantum::default(),
        ))
    };
    assert!(prepare(&db)?.is_some(), "the original exact prefix is authored");
    let previous = crate::opening_catalog::head(&db, &root, "white")?;
    let staged = crate::opening_catalog::reserve(&db, &root, "white")?;
    let lines = db.prepare("SELECT id FROM active_opening_routes")?.query_map([], |r| r.get::<_,String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for line in lines {
        crate::opening_catalog::stage_line(&db, &root, "white", staged, &line)?;
    }
    let replies = db.prepare("SELECT id FROM active_cards WHERE kind='opening'")?
        .query_map([], |r| r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    for reply in replies {
        crate::opening_catalog::stage_reply(&db, &root, "white", staged, &reply, None)?;
    }
    let revision = db.query_row("SELECT revision FROM opening_line_revision WHERE repertoire=?1",
        [&root], |r| r.get(0))?;
    let replies = crate::opening_catalog::reply_revision(&db, &root)?;
    assert!(crate::opening_catalog::publish(&db, &root, "white", previous, staged, revision, replies)?);
    assert_eq!(crate::opening_catalog::line_epoch(&db,&exact.line)?, Some(exact.route_epoch));
    assert!(opening_retry::offer(&db, assessment, &entry.card)?.is_some(),
        "an uninterrupted Catalog head switch preserves its checkpoint");
    crate::opening_catalog::archive_line(&db, &root)?;
    assert!(opening_retry::offer(&db, assessment, &entry.card)?.is_some(),
        "the transposition preserves the exact reply incarnation");
    assert!(prepare(&db)?.is_none(),
        "a transposition cannot authorize a retired exact prelude");
    db.execute(
        "UPDATE daily_day SET high_water=(SELECT sequence FROM daily_clock WHERE singleton=1)
             WHERE day=?1", [&day.key],
    )?;
    daily_store::prepare_test_day(&mut db, now)?;
    review::next_at(&mut db, study::Next { after: None, dataset: None }, now)?
        .context("ordinary issuance through the independent authored route")?;
    let (actual, route): (String, String) = db.query_row(
        "SELECT q.card_id,json_extract(p.plan,'$.line') FROM queue_issued q
             JOIN queue_opening_pass p ON p.work=q.work",
        [], |row| Ok((row.get(0)?,row.get(1)?)),
    )?;
    assert_eq!(actual, entry.card);
    assert_ne!(route, exact.line);
    assert!(opening_retry::offer(&db, assessment, &entry.card)?.is_some(),
        "ordinary independent issuance does not settle a different route's obligation");
    crate::opening_catalog::archive_line(&db, &exact.line)?;
    assert!(opening_retry::offer(&db, assessment, &entry.card)?.is_none());
    let restored = catalog::save_opening(
        &db,
        &catalog::OpeningInput {
            name: "Restored identical route".into(), color: "white".into(),
            route: chess::parse_gap_pgn("1. Nf3 Nf6 2. g3 g6 3. Bg2 Bg7 4. O-O *")?.main,
            start_at: 6,
        },
        Some(&root),
    )?;
    assert_eq!(restored, exact.line, "the actual Catalog restored the same payload");
    assert_ne!(crate::opening_catalog::line_epoch(&db,&restored)?, Some(exact.route_epoch));
    assert_eq!(crate::opening_catalog::reply_epoch(&db,&entry.card)?,Some(epoch));
    assert!(opening_retry::offer(&db, assessment, &entry.card)?.is_none(),
        "a restored line and continuously live transposed reply must not revive its old miss");
    Ok(())
}

#[test]
fn alternate_routes_stop_after_first_unadmitted_probe() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let db = crate::db::Database::init(&directory.path().join("alternate-budget.sqlite3"))?;
    let route = chess::parse_gap_pgn("1. e4 e5 2. Nf3 *")?.main;
    let repertoire = catalog::save_opening(
        &db,
        &catalog::OpeningInput {
            name: "Two witnessed moves".into(),
            color: "white".into(),
            route: route.clone(),
            start_at: 0,
        },
        None,
    )?;
    for opponent in ["b8c6", "g8f6", "d7d6", "f8c5", "c7c6", "a7a6", "b7b6", "f7f6"] {
        let mut alternative = route.clone();
        alternative.moves.push(opponent.to_owned());
        catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Alternate".into(), color: "white".into(),
            route: alternative, start_at: 0,
        }, Some(&repertoire))?;
    }
    let (line, raw): (String, String) = db.query_row(
        "SELECT id,route FROM active_opening_routes WHERE id=?1",
        [&repertoire],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let prepared = study_content::prepare_test(&db, &repertoire, "white", &route)?;
    let content = RouteContent {
        line,
        version: chess::id(&[&raw]),
        route,
        start_at: 0,
        checkpoint: None,
        repertoire,
        color: "white".into(),
        prepared,
    };
    let witnesses: HashMap<_, _> = content
        .prepared
        .authored_occurrences()
        .map(|(ply, card)| {
            (
                card.to_owned(),
                Witness {
                    member: Member {
                        ply,
                        card: card.to_owned(),
                        schedule: 0,
                        availability: 0,
                        pending_after: None,
                        pending_accepted_at: None,
                        obligation: None,
                        opening_retry: None,
                        introduction: false,
                        review_slot: true,
                        game: None,
                    },
                    content: content.clone(),
                    focus: None,
                },
            )
        })
        .collect();
    assert_eq!(witnesses.len(), 2);
    let addressed = Cell::new(0);
    let cards = witnesses
        .keys()
        .map(String::as_str)
        .inspect(|_| addressed.set(addressed.get() + 1));
    let mut remaining = 0;
    let mut group_probes = MAX_GROUP_ROUTE_PROBES;
    let quantum = super::super::Quantum::default();
    let alternates = crate::daily_plan::complete_inline(alternate_routes(
        &db,
        cards,
        &witnesses,
        &mut remaining,
        &mut group_probes,
        Instant::now() + Duration::from_secs(3),
        &quantum,
    ))?;
    assert!(alternates.is_empty());
    assert_eq!(group_probes, MAX_GROUP_ROUTE_PROBES - 8);
    assert_eq!(
        addressed.get(),
        1,
        "the first budget failure must stop further probes"
    );
    Ok(())
}

#[test]
fn ready_group_keeps_late_anchor_on_shortest_prefix() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut db = crate::db::Database::init(&directory.path().join("shortest-prefix.sqlite3"))?;
    crate::catalog::save_opening(
        &db,
        &crate::catalog::OpeningInput {
            name: "Italian".into(),
            color: "white".into(),
            route: chess::parse_gap_pgn(
                "1. e4 e5 2. Nf3 Nc6 3. Bc4 Bc5 4. c3 Nf6 5. d4 exd4 6. b4 *",
            )?.main,
            start_at: 0,
        },
        None,
    )?;
    let now = chrono::Utc::now().timestamp();
    db.execute("UPDATE new_opening_settings SET opening_limit=0", [])?;
    db.execute(
        "INSERT INTO learning
             SELECT id,5,3,?1,CASE WHEN answers IN (json_array('c2c3'),json_array('b2b4')) THEN ?2 ELSE ?1 END
             FROM active_cards WHERE kind='opening'",
        (now - 172_800, now + 172_800),
    )?;
    while !queue_store::seed_batch(&mut db)? {}
    daily_store::prepare_test_day(&mut db, now)?;
    let day = daily_store::day_at(now)?;
    db.execute("UPDATE daily_due SET ordinal=ordinal+100 WHERE kind='opening'", [])?;
    assert_eq!(db.execute(
        "UPDATE daily_due SET ordinal=0
             WHERE day=?1 AND generation=(SELECT due_head FROM daily_day WHERE day=?1)
               AND card_id=(SELECT id FROM active_cards WHERE answers=json_array('d2d4'))",
        [&day],
    )?, 1);
    db.execute("UPDATE study_order_state SET basis=NULL", [])?;
    daily_store::order::prepare_test(&mut db, now)?;

    let entry = daily_store::order::head(&db, &day)?.context("ready anchor pass")?;
    let pass: Pass = serde_json::from_str(entry.opening_pass.as_deref().context("opening pass")?)?;
    let plies: Vec<_> = pass.members.iter().map(|member| member.ply).collect();
    assert_eq!(plies, [0, 2, 4, 8]);
    assert_eq!(pass.route.moves.len(), 9);
    let issued = review::next_at(&mut db, study::Next { after: None, dataset: None }, now)?
        .context("issued shortest pass")?;
    assert_eq!(serde_json::to_value(issued)?["opening"]["prompts"], 5);
    Ok(())
}

#[test]
fn ordinary_spanish_chain_survives_restart_and_charges_each_issued_target() -> Result<()> {
    ordinary_spanish_pass(0)
}

#[test]
fn ordinary_spanish_mixes_reviews_and_allocated_introductions() -> Result<()> {
    ordinary_spanish_pass(2)
}

fn ordinary_spanish_pass(reviews: i64) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("ordinary-spanish.sqlite3");
    let mut db = crate::db::Database::init(&path)?;
    let now = chrono::Utc::now().timestamp();
    let day = daily_store::day_at(now)?;
    db.execute("UPDATE new_opening_settings SET opening_limit=?1,tactic_limit=0", [8 - reviews])?;
    catalog::save_opening(&db, &catalog::OpeningInput {
        name: "Open Spanish".into(), color: "white".into(),
        route: chess::parse_gap_pgn(
            "1. e4 e5 2. Nf3 Nc6 3. Bb5 a6 4. Ba4 Nf6 5. O-O Nxe4 6. d4 b5 7. Bb3 d5 8. dxe5 Be6 9. c3 *",
        )?.main,
        start_at: 0,
    }, None)?;
    if reviews != 0 {
        db.execute(
            "INSERT INTO learning SELECT id,5,3,?1,?1 FROM active_cards
                 WHERE answers IN (json_array('e2e4'),json_array('g1f3'))",
            [now - 172_800],
        )?;
    }
    while !queue_store::seed_batch(&mut db)? {}
    daily_store::prepare_test_day(&mut db, now)?;
    let entry = daily_store::order::head(&db, &day)?.context("prepared ordinary pass")?;
    let pass: Pass = serde_json::from_str(entry.opening_pass.as_deref().context("prepared members")?)?;
    assert_eq!(pass.members.iter().map(|member| member.ply).collect::<Vec<_>>(),
        [0, 2, 4, 6, 8, 10, 12, 14]);
    let charged = |db: &Connection| -> Result<i64> {
        Ok(db.query_row("SELECT opening_charged FROM daily_day WHERE day=?1",
            [&day], |row| row.get(0))?)
    };
    assert_eq!(charged(&db)?, 0);
    let mut view = serde_json::to_value(review::next_at(&mut db,
        study::Next { after: None, dataset: None }, now)?.context("issued ordinary Spanish")?)?;
    let run = view["opening"]["run"].clone();
    let dataset = view["dataset"].clone();
    let command = |db: &mut Connection, view: &serde_json::Value, action| -> Result<serde_json::Value> {
        Ok(review::opening_command_at(db, serde_json::from_value(json!({
            "dataset": dataset, "run": view["opening"]["run"],
            "revision": view["opening"]["revision"], "action": action,
        }))?, now)?["view"].clone())
    };
    for (index, movement) in ["e2e4","g1f3","f1b5","b5a4","e1g1","d2d4","a4b3","d4e5"].into_iter().enumerate() {
        assert_eq!(view["opening"]["run"], run);
        assert_eq!(charged(&db)?, (index as i64 + 1 - reviews).max(0));
        view = command(&mut db, &view, json!({"kind":"play","movement":movement}))?;
        assert_eq!(view["opening"]["feedback"]["rating"], "Good");
        assert_eq!(charged(&db)?, (index as i64 + 1 - reviews).max(0));
        if index == 2 {
            drop(db);
            db = crate::db::Database::open(&path)?;
            queue_store::invalidate_saved_order(&db)?;
        }
        if index != 7 {
            db.flush_prepared_statement_cache();
            db.authorizer(Some(|event: AuthContext| match event.action {
                AuthAction::Read { table_name: "opening_catalog_line", column_name: "drill_path" | "drill_root" }
                | AuthAction::Read { table_name: "daily_new", column_name: "parents" } => Authorization::Deny,
                _ => Authorization::Allow,
            }));
            view = command(&mut db, &view, json!({"kind":"advance"}))?;
            db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        }
    }
    assert_eq!(charged(&db)?, 8 - reviews);
    assert_eq!(db.query_row("SELECT count(*) FROM attempts WHERE result IS NOT NULL", [],
        |row| row.get::<_,i64>(0))?, 8);
    Ok(())
}

#[test]
fn retained_review_advances_with_paused_stale_intake_and_no_unrelated_catalog_read() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut db = crate::db::Database::init(&directory.path().join("review-pass.sqlite3"))?;
    let now = chrono::Utc::now().timestamp();
    catalog::save_opening(&db, &catalog::OpeningInput {
        name: "Review pair".into(), color: "white".into(),
        route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 *")?.main, start_at: 0,
    }, None)?;
    db.execute("INSERT INTO learning SELECT id,5,3,?1,?1 FROM active_cards", [now - 172_800])?;
    while !queue_store::seed_batch(&mut db)? {}
    daily_store::prepare_test_day(&mut db, now)?;
    let view = serde_json::to_value(review::next_at(&mut db,
        study::Next { after: None, dataset: None }, now)?.context("issued review pair")?)?;
    let command = |view: &serde_json::Value, action| serde_json::from_value(json!({
        "dataset": view["dataset"], "run": view["opening"]["run"],
        "revision": view["opening"]["revision"], "action": action,
    }));
    let accepted = review::opening_command_at(&mut db, command(&view, json!({"kind":"play","movement":"e2e4"}))?, now)?;
    assert_eq!(accepted["view"]["opening"]["feedback"]["rating"], "Good");
    db.execute("UPDATE new_opening_settings SET paused=1", [])?;
    db.execute("UPDATE daily_day SET openings_version=NULL", [])?;
    db.flush_prepared_statement_cache();
    db.authorizer(Some(|event: AuthContext| match event.action {
        AuthAction::Read { table_name: "active_cards", .. } if event.accessor.is_none() => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    let next = review::opening_command_at(&mut db,
        command(&accepted["view"], json!({"kind":"advance"}))?, now)?;
    db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    assert_eq!(next["view"]["opening"]["run"], view["opening"]["run"]);
    assert_eq!(next["view"]["opening"]["role"], "scheduled");
    assert_eq!(next["view"]["opening"]["phase"], "prompt");
    Ok(())
}

#[test]
fn dependent_introduction_mix_uses_only_current_ready_lanes() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut db = crate::db::Database::init(&directory.path().join("mix-pass.sqlite3"))?;
    let now = chrono::Utc::now().timestamp();
    let day = daily_store::day_at(now)?;
    catalog::save_opening(&db, &catalog::OpeningInput {
        name: "Introduction chain".into(), color: "white".into(),
        route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Bb5 *")?.main, start_at: 0,
    }, None)?;
    db.execute(
        "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES('due-tactic','tactic','Due','white',?1,'due-tactic',json_array('e2e4'))",
        [chess::fen(&chess::position("")?)],
    )?;
    db.execute("INSERT INTO learning VALUES('due-tactic',5,3,?1,?1)", [now - 172_800])?;
    db.execute("UPDATE new_opening_settings SET opening_limit=3,tactic_limit=0", [])?;
    while !queue_store::seed_batch(&mut db)? {}
    daily_store::prepare_test_day(&mut db, now)?;
    db.execute("UPDATE daily_day SET mix_balance=1000000 WHERE day=?1", [&day])?;
    db.execute("UPDATE study_order_state SET basis=NULL", [])?;
    daily_store::order::prepare_test(&mut db, now)?;
    let mut view = serde_json::to_value(review::next_at(&mut db,
        study::Next { after: None, dataset: None }, now)?.context("issued chain")?)?;
    let run = view["opening"]["run"].clone();
    let balance = |db: &Connection| -> Result<i64> {
        Ok(db.query_row("SELECT mix_balance FROM daily_day WHERE day=?1", [&day], |r| r.get(0))?)
    };
    let command = |db: &mut Connection, view: &serde_json::Value, action| -> Result<serde_json::Value> {
        Ok(review::opening_command_at(db, serde_json::from_value(json!({
            "dataset": view["dataset"], "run": view["opening"]["run"],
            "revision": view["opening"]["revision"], "action": action,
        }))?, now)?["view"].clone())
    };
    for movement in ["e2e4", "g1f3"] {
        let before = balance(&db)?;
        view = command(&mut db, &view, json!({"kind":"play","movement":movement}))?;
        assert_eq!(view["opening"]["feedback"]["rating"], "Good");
        view = command(&mut db, &view, json!({"kind":"advance"}))?;
        assert_eq!(view["opening"]["run"], run);
        assert_eq!(balance(&db)?, crate::daily_plan::opening_pass_balance(before, 1, 1, true));
    }
    Ok(())
}

#[test]
fn published_independent_route_retry_preempts_prepared_introduction() -> Result<()> {
    independent_route_retry(false, false, false)
}

#[test]
fn held_possible_retry_does_not_accept_changed_for_valid_retained_advance() -> Result<()> {
    independent_route_retry(true, false, false)
}

#[test]
fn unwitnessed_pending_opening_does_not_accept_changed_for_retained_advance() -> Result<()> {
    independent_route_retry(false, true, false)
}

#[test]
fn obsolete_spacing_checkpoint_does_not_delay_retained_advance() -> Result<()> {
    independent_route_retry(false, false, true)
}

fn independent_route_retry(held: bool, unwitnessed: bool, obsolete: bool) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut db = crate::db::Database::init(&directory.path().join("priority-pass.sqlite3"))?;
    let now = chrono::Utc::now().timestamp();
    let day = daily_store::day_at(now)?;
    catalog::save_opening(&db, &catalog::OpeningInput {
        name: "Ordinary".into(), color: "white".into(),
        route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 *")?.main, start_at: 0,
    }, None)?;
    while !queue_store::seed_batch(&mut db)? {}
    daily_store::prepare_test_day(&mut db, now)?;
    let active = review::next_at(&mut db, study::Next { after: None, dataset: None }, now)?
        .context("issued ordinary pass")?;
    let view = serde_json::to_value(active)?;
    let command = |view: &serde_json::Value, action| serde_json::from_value(json!({
        "dataset": view["dataset"], "run": view["opening"]["run"],
        "revision": view["opening"]["revision"], "action": action,
    }));
    let line = catalog::save_opening(&db, &catalog::OpeningInput {
        name: "Independent retry".into(), color: "white".into(),
        route: chess::parse_gap_pgn("1. d4 *")?.main, start_at: 0,
    }, None)?;
    let (card, version, epoch, raw): (String, String, i64, String) = db.query_row(
        "SELECT c.id,c.answer_version,r.epoch,a.route FROM cards c
             JOIN current_opening_catalog_reply r ON r.card=c.id
             JOIN active_opening_routes a ON a.id=?1 WHERE c.repertoire_id=?1",
        [&line], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)),
    )?;
    db.execute("INSERT INTO learning VALUES(?1,5,3,?2,?2)", (&card, now - 86_400))?;
    db.execute("INSERT INTO attempts(card_id) VALUES(?1)", [&card])?;
    let assessment = db.last_insert_rowid();
    let address = opening_retry::Address {
        route_epoch: crate::opening_catalog::line_epoch(&db, &line)?.context("current route")?,
        line, version: chess::id(&[&raw]), ply: 0,
    };
    opening_retry::record(&db, &address, &card, &version, epoch, assessment, None, 0)?;
    db.execute("UPDATE opening_route_miss SET required_completions=3 WHERE assessment=?1", [assessment])?;
    if !unwitnessed {
        for other in ["other-a", "other-b"] {
            opening_retry::completed(&db, other)?;
        }
    }
    let accepted = review::opening_command_at(&mut db, command(&view, json!({"kind":"play","movement":"e2e4"}))?, now)?;
    assert_eq!(accepted["view"]["opening"]["feedback"]["rating"], "Good");
    while !queue_store::seed_batch(&mut db)? {}
    if obsolete {
        db.execute("UPDATE opening_route_miss SET route_epoch=route_epoch+1 WHERE assessment=?1", [assessment])?;
        daily_store::prepare_test_day(&mut db, now)?;
        assert!(db.query_row("SELECT EXISTS(SELECT 1 FROM opening_route_miss WHERE assessment=?1)",
            [assessment], |row| row.get::<_,bool>(0))?);
        assert!(!opening_retry::possibly_ready(&db)?);
        db.execute("UPDATE study_order_state SET basis=NULL", [])?;
        let resumed = review::opening_command_at(&mut db,
            command(&accepted["view"], json!({"kind":"advance"}))?, now)?;
        assert_eq!(resumed["view"]["opening"]["run"], view["opening"]["run"]);
        assert_eq!(resumed["view"]["opening"]["role"], "teach");
        return Ok(());
    }
    if held || unwitnessed {
        if held {
            queue_store::hold_card(&db, &card, "opening", None)?;
        } else {
            db.execute(
                "INSERT INTO queue_pending(card_id,kind,availability,available_after,accepted_at)
                     SELECT card_id,kind,availability_version,0,?2 FROM prepared_queue WHERE card_id=?1",
                (&card,now),
            )?;
        }
        let advance = command(&accepted["view"], json!({"kind":"advance"}))?;
        assert!(matches!(review::opening_command_at(&mut db, advance, now),
            Err(error) if error.is::<Preparing>()));
        assert_eq!(db.query_row("SELECT opening_charged FROM daily_day WHERE day=?1", [&day], |r| r.get::<_,i64>(0))?, 1);
        daily_store::prepare_test_day(&mut db, now)?;
        let resumed = review::opening_command_at(&mut db,
            command(&accepted["view"], json!({"kind":"advance"}))?, now)?;
        assert_eq!(resumed["view"]["opening"]["run"], view["opening"]["run"]);
        assert_eq!(resumed["view"]["opening"]["role"], "teach");
        return Ok(());
    }
    daily_store::prepare_test_day(&mut db, now)?;
    let head = daily_store::order::head(&db, &day)?.context("published retry")?;
    let plan: Pass = serde_json::from_str(head.opening_pass.as_deref().context("retry witness")?)?;
    assert_eq!(plan.members[0].opening_retry, Some(assessment));
    let changed = review::opening_command_at(&mut db, command(&accepted["view"], json!({"kind":"advance"}))?, now)?;
    assert_eq!(changed["view"]["opening"]["phase"], "changed");
    assert_eq!(db.query_row("SELECT opening_charged FROM daily_day WHERE day=?1", [&day], |r| r.get::<_,i64>(0))?, 1);
    Ok(())
}

#[test]
fn planner_prerequisites_are_metered_and_recover_on_the_same_slot() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut db = crate::db::Database::init(&directory.path().join("prerequisites.sqlite3"))?;
    crate::catalog::save_opening(&db, &crate::catalog::OpeningInput {
        name: "Two opening targets".into(),
        color: "white".into(),
        route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 *")?.main,
        start_at: 0,
    }, None)?;
    let now = chrono::Utc::now().timestamp();
    let day = daily_store::day_at(now)?;
    while !queue_store::seed_batch(&mut db)? {}
    daily_store::prepare_test_day(&mut db, now)?;
    // Seed the same staged allocation representation used by the
    // worker's large-lane publication before issuing any target.
    let generation = daily_store::stage_allocation(day.clone(), "opening")(&mut db)?;
    db.execute(
        "INSERT INTO daily_new SELECT day,card_id,kind,ordinal,availability_version,parents,waiting,committed,?2
             FROM daily_new WHERE day=?1 AND kind='opening' AND generation=0 AND committed=0",
        (&day,generation),
    )?;
    db.execute(
        "INSERT INTO daily_new_parent SELECT n.generation,p.value,n.card_id
             FROM daily_new n CROSS JOIN json_each(n.parents) p
             WHERE n.day=?1 AND n.kind='opening' AND n.generation=?2",
        (&day,generation),
    )?;
    db.execute("DELETE FROM daily_new WHERE day=?1 AND kind='opening' AND generation=0 AND committed=0", [&day])?;
    db.execute("UPDATE daily_new_stage SET expires=NULL WHERE generation=?1", [generation])?;
    db.execute("UPDATE daily_day SET opening_new_head=?2 WHERE day=?1", (&day,generation))?;
    let child_slot = |db: &Connection| -> Result<(String, i64, i64)> {
        Ok(db.query_row(
            "SELECT n.card_id,n.ordinal,n.waiting FROM daily_new n JOIN cards c ON c.id=n.card_id
                 WHERE n.day=?1 AND n.committed=0 AND c.answers=json_array('g1f3')",
            [&day], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?)
    };
    let (child, ordinal, waiting) = child_slot(&db)?;
    assert_eq!(waiting, 1);

    db.flush_prepared_statement_cache();
    db.authorizer(Some(|context: AuthContext| match context.action {
        AuthAction::Read { table_name: "daily_new", column_name: "parents" } => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    db.execute("UPDATE study_order_state SET basis=NULL", [])?;
    daily_store::order::prepare_test(&mut db, now)?;
    let entry = daily_store::order::head(&db, &day)?.context("ready parent")?;
    let pass: Pass = serde_json::from_str(entry.opening_pass.as_deref().context("parent witness")?)?;
    assert_eq!(pass.members.len(), 1, "unavailable optional prerequisite evidence leaves the parent");
    assert_ne!(pass.members[0].card, child);
    db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    db.execute("UPDATE study_order_state SET basis=NULL", [])?;
    daily_store::order::prepare_test(&mut db, now)?;
    let entry = daily_store::order::head(&db, &day)?.context("prepared parent and child")?;
    let pass: Pass = serde_json::from_str(entry.opening_pass.as_deref().context("group witness")?)?;
    assert_eq!(pass.members.len(), 2);
    assert_eq!(pass.members[1].card, child);

    let active = review::next_at(&mut db, study::Next { after: None, dataset: None }, now)?
        .context("parent attempt")?;
    let view = serde_json::to_value(active)?;
    let command = |view: &serde_json::Value, action| serde_json::from_value(json!({
        "dataset": view["dataset"], "run": view["opening"]["run"],
        "revision": view["opening"]["revision"], "action": action,
    }));
    let accepted = review::opening_command_at(&mut db, command(&view, json!({"kind":"play","movement":"e2e4"}))?, now)?;
    assert_eq!(accepted["view"]["opening"]["feedback"]["rating"], "Good");
    assert_eq!(child_slot(&db)?, (child.clone(), ordinal, 0));
    // Represent the accepted parent's deferred tail using the actual
    // staged-generation dependency and accepted-parent worker marker.
    let generation = daily_store::day(&db, &day)?.context("day")?.opening_head;
    assert!(generation > 0);
    db.execute("UPDATE daily_new SET waiting=1 WHERE day=?1 AND generation=?2 AND card_id=?3", (&day,generation,&child))?;
    db.execute("INSERT INTO daily_new_parent VALUES(?1,?2,?3)", (generation,&pass.members[0].card,&child))?;
    db.execute("INSERT INTO daily_new_unlock VALUES(?1,?2)", (generation,&pass.members[0].card))?;

    // A pending confirmation which is still waiting cannot preempt the
    // already prepared introduction, even when it invalidates the order.
    db.execute(
        "INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured)
             VALUES('waiting-capture','tactic','Waiting','white',?1,?2,json_array('e2e4'),1)",
        (chess::fen(&chess::position("")?), chess::position_id(&chess::position("")?)),
    )?;
    crate::capture_recall::restart(&db, "waiting-capture", opening_retry::completion_basis(&db)?)?;
    queue_store::enqueue_capture_recall(&db, "waiting-capture", now)?;
    assert!(crate::capture_recall::waiting(&db, "waiting-capture")?);
    db.flush_prepared_statement_cache();
    db.authorizer(Some(|context: AuthContext| match context.action {
        AuthAction::Read { table_name: "opening_catalog_line", column_name: "drill_path" | "drill_root" }
        | AuthAction::Read { table_name: "daily_new", column_name: "parents" } => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    let next = review::opening_command_at(&mut db, command(&accepted["view"], json!({"kind":"advance"}))?, now)?;
    db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    assert_eq!(next["view"]["opening"]["run"], view["opening"]["run"]);
    assert_eq!(next["view"]["opening"]["role"], "teach");
    assert_eq!(db.query_row("SELECT card_id FROM queue_issued WHERE kind='opening'", [], |row| row.get::<_, String>(0))?, child);
    assert!(!db.query_row("SELECT EXISTS(SELECT 1 FROM daily_new_parent WHERE (generation,parent,child)=(?1,?2,?3))",
        (generation,&pass.members[0].card,&child), |row| row.get::<_,bool>(0))?);
    assert_eq!(db.query_row("SELECT opening_charged FROM daily_day WHERE day=?1", [&day], |row| row.get::<_,i64>(0))?, 2);

    Ok(())
}
