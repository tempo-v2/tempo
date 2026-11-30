use super::*;
use crate::{catalog, daily_plan, queue_store, study_store};
use chrono::Utc;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use serde_json::json;

const OPENING: [&str; 11] = [
    "e2e4", "e7e5", "g1f3", "b8c6", "f1b5", "a7a6", "b5a4", "g8f6", "e1g1", "f8e7", "f1e1",
];

struct Fixture {
    _files: tempfile::TempDir,
    db: Connection,
    dataset: String,
    cards: Vec<String>,
    now: i64,
}

impl Fixture {
    fn new(due: &[usize]) -> Result<Self> {
        Self::with_route(due, &OPENING)
    }

    fn with_route(due: &[usize], moves: &[&str]) -> Result<Self> {
        let files = tempfile::tempdir()?;
        let db = crate::db::Database::init(&files.path().join("opening.sqlite3"))?;
        let now = Utc::now().timestamp();
        let route = chess::Route {
            fen: String::new(),
            moves: moves.iter().copied().map(str::to_owned).collect(),
        };
        let repertoire = catalog::apply_opening(
            &db,
            &catalog::prepare_opening(&catalog::OpeningInput {
                name: "Authored line".into(),
                color: "white".into(),
                start_at: 0,
                route: route.clone(),
            })?,
            None,
            false,
        )?;
        let mut cards = Vec::new();
        for index in 0..moves.len().div_ceil(2) {
            let position = chess::position_id(&chess::board_at(&route, index * 2)?);
            let card: String = db.query_row(
                "SELECT id FROM cards WHERE repertoire_id=?1 AND position_id=?2",
                (&repertoire, position),
                |r| r.get(0),
            )?;
            let date = if due.contains(&index) {
                now - 100 + index as i64
            } else {
                now + 86_400
            };
            db.execute(
                "INSERT INTO learning VALUES(?1,3.0,5.0,?2,?3)",
                (&card, now - 172_800, date),
            )?;
            cards.push(card);
        }
        let dataset = db::dataset(&db)?;
        Ok(Self {
            _files: files,
            db,
            dataset,
            cards,
            now,
        })
    }

    fn prepare(&mut self) -> Result<()> {
        while !queue_store::seed_batch(&mut self.db)? {}
        daily_store::prepare_test_day(&mut self.db, self.now)?;
        Ok(())
    }

    fn next(&mut self) -> Result<Value> {
        Ok(serde_json::to_value(review::next(
            &mut self.db,
            study::Next {
                after: None,
                dataset: None,
            },
        )?)?)
    }

    fn legacy_full_route(&mut self) -> Result<Value> {
        self.next()?;
        // Recreate the persisted schema-35 shape of an already issued run.
        // New runs must never acquire this mode from current selection.
        self.db.execute(
            "UPDATE opening_root_run SET full_route=1,prompts=(
                 SELECT count(*) FROM opening_root_step s
                 WHERE (s.day,s.generation,s.route)=(opening_root_run.day,opening_root_run.generation,opening_root_run.route))
             WHERE run=(SELECT run FROM opening_line_current)",
            [],
        )?;
        Ok(serde_json::to_value(current(&self.db)?.unwrap())?)
    }

    fn input(&self, view: &Value, action: Value) -> Value {
        json!({"dataset":self.dataset,"run":view["opening"]["run"],
               "revision":view["opening"]["revision"], "action":action})
    }

    fn command_at(&mut self, input: Value, now: i64) -> Result<Value> {
        Ok(command(&mut self.db, serde_json::from_value(input)?, now)?["view"].clone())
    }

    fn send(&mut self, view: &Value, action: Value) -> Result<Value> {
        self.command_at(self.input(view, action), self.now)
    }

    fn play(&mut self, view: &Value, movement: &str) -> Result<Value> {
        self.send(view, json!({"kind":"play","movement":movement}))
    }

    fn advance(&mut self, view: &Value) -> Result<Value> {
        if view["opening"]["phase"] == "correction"
            && let Some(move_) = view["opening"]["guide"].as_str()
        {
            return self.play(view, move_);
        }
        self.send(view, json!({"kind":"advance"}))
    }

    fn schedules(&self) -> Result<Vec<(String, i64, i64)>> {
        let mut stmt = self
            .db
            .prepare("SELECT card_id,last_at,due_at FROM learning ORDER BY card_id")?;
        Ok(stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }
}

#[test]
fn republishing_openings_retains_dependents_of_a_pending_rooted_teach() -> Result<()> {
    let mut f = Fixture::with_route(&[], &OPENING[..3])?;
    f.db.execute(
        "DELETE FROM learning WHERE card_id IN (?1,?2)",
        (&f.cards[0], &f.cards[1]),
    )?;
    f.prepare()?;
    let first = f.next()?;
    assert_eq!(first["opening"]["guide"], "e2e4");
    assert_eq!(first["opening"]["prompts"], 2);
    f.db.execute("UPDATE daily_day SET openings_version=NULL", [])?;
    f.prepare()?;
    assert_eq!(
        f.db.query_row(
            "SELECT n.waiting,n.committed
             FROM daily_day d JOIN daily_new n ON (n.day,n.generation)=(d.day,d.opening_new_head)
             WHERE n.card_id=?1",
            [&f.cards[1]],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?)),
        )?,
        (1, false)
    );
    let accepted = f.play(&first, "e2e4")?;
    assert_eq!(accepted["opening"]["feedback"]["rating"], "Good");
    let next = f.advance(&accepted)?;
    assert_eq!(next["opening"]["run"], first["opening"]["run"]);
    assert_eq!(next["opening"]["guide"], "g1f3");
    let completed = f.play(&next, "g1f3")?;
    assert_eq!(completed["opening"]["phase"], "complete");
    assert_eq!(completed["opening"]["feedback"]["rating"], "Good");
    assert_eq!(
        f.db.query_row("SELECT opening_charged FROM daily_day", [], |r| r
            .get::<_, u32>(0))?,
        2
    );
    Ok(())
}

#[test]
fn rooted_teach_advance_waits_for_a_current_opening_lane() -> Result<()> {
    for retained in [true, false] {
        let mut f = Fixture::with_route(&[], &OPENING[..3])?;
        f.db.execute(
            "DELETE FROM learning WHERE card_id IN (?1,?2)",
            (&f.cards[0], &f.cards[1]),
        )?;
        f.prepare()?;
        let first = f.next()?;
        assert_eq!(first["opening"]["guide"], "e2e4");
        f.db.execute("UPDATE daily_day SET openings_version=NULL", [])?;
        let accepted = f.play(&first, "e2e4")?;
        assert_eq!(accepted["opening"]["feedback"]["rating"], "Good");
        let advance = f.input(&accepted, json!({"kind":"advance"}));
        let schedule = f.schedules()?;
        let error = f.command_at(advance.clone(), f.now).unwrap_err();
        assert!(error.is::<daily_store::Preparing>());
        assert_eq!(serde_json::to_value(current(&f.db)?.unwrap())?, accepted);
        assert_eq!(f.schedules()?, schedule);
        assert_eq!(
            f.db.query_row("SELECT opening_charged FROM daily_day", [], |r| r
                .get::<_, u32>(0))?,
            1
        );
        assert_eq!(
            f.db.query_row("SELECT count(*) FROM opening_line_receipt", [], |r| r
                .get::<_, u32>(0))?,
            1
        );

        f.prepare()?;
        // An unrelated lane can be stale while the opening lane is current.
        f.db.execute("UPDATE daily_day SET tactics_version=NULL", [])?;
        if !retained {
            f.db.execute("DELETE FROM daily_new WHERE card_id=?1", [&f.cards[1]])?;
        }
        let resumed = f.command_at(advance.clone(), f.now)?;
        assert_eq!(f.command_at(advance, f.now)?, resumed);
        assert_eq!(resumed["opening"]["run"], first["opening"]["run"]);
        assert_eq!(f.schedules()?, schedule);
        if retained {
            assert_eq!(resumed["opening"]["guide"], "g1f3");
            let completed = f.play(&resumed, "g1f3")?;
            assert_eq!(completed["opening"]["phase"], "complete");
            assert_eq!(completed["opening"]["feedback"]["rating"], "Good");
        } else {
            assert_eq!(resumed["opening"]["phase"], "changed");
        }
        assert_eq!(
            f.db.query_row("SELECT opening_charged FROM daily_day", [], |r| r
                .get::<_, u32>(0))?,
            if retained { 2 } else { 1 }
        );
    }
    Ok(())
}

#[test]
fn continuous_due_reviews_each_grade_and_only_those_move_learning() -> Result<()> {
    let mut f = Fixture::new(&[1, 3, 5])?;
    f.prepare()?;
    let initial = f.schedules()?;
    let mut view = f.next()?;
    assert_eq!(view["activity_mode"], "opening_line");
    assert_eq!(view["opening"]["role"], "recall");
    assert_eq!(view["opening"]["reviews_remaining"], 3);
    assert_eq!(review::counts(&mut f.db)?.unwrap()["reviews"], 3);
    let run = view["opening"]["run"].clone();
    for (index, movement) in OPENING.into_iter().step_by(2).enumerate() {
        assert_eq!(view["opening"]["index"], index);
        assert_eq!(view["opening"]["run"], run);
        assert_eq!(
            view["opening"]["role"],
            if index % 2 == 0 {
                "recall"
            } else {
                "scheduled"
            }
        );
        let before = f.schedules()?;
        if index % 2 == 0 {
            f.db.flush_prepared_statement_cache();
            f.db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
                AuthAction::Read {
                    table_name:
                        "learning"
                        | "deck"
                        | "daily_due"
                        | "openings"
                        | "opening_review_plan"
                        | "opening_miss_receipts",
                    ..
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }));
        }
        let intent = f.input(&view, json!({"kind":"play","movement":movement}));
        let accepted = f.command_at(intent.clone(), f.now)?;
        f.db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        if index % 2 == 0 {
            assert_eq!(f.schedules()?, before);
            assert!(accepted["opening"]["feedback"]["rating"].is_null());
        } else {
            assert_eq!(accepted["opening"]["feedback"]["rating"], "Good");
            assert_eq!(accepted["opening"]["reviews_remaining"], 2 - index / 2);
            assert_eq!(
                review::counts(&mut f.db)?.unwrap()["reviews"],
                2 - index / 2
            );
        }
        view = if index < 5 {
            f.advance(&accepted)?
        } else {
            accepted.clone()
        };
        let changes = f.db.total_changes();
        assert_eq!(f.command_at(intent, f.now + 1)?, accepted);
        assert_eq!(f.db.total_changes(), changes);
    }
    assert_eq!(view["opening"]["phase"], "complete");
    assert_eq!(
        f.schedules()?
            .iter()
            .zip(initial)
            .filter(|(a, b)| *a != b)
            .count(),
        3
    );
    let after = f.schedules()?;
    let practice = f.send(&view, json!({"kind":"repeat"}))?;
    assert_ne!(practice["opening"]["run"], run);
    assert_eq!(practice["opening"]["role"], "rehearsal");
    let correction = f.play(&practice, "a2a3")?;
    assert_eq!(correction["opening"]["phase"], "correction");
    assert_eq!(correction["opening"]["feedback"]["shown"], "e2e4");
    assert!(correction["opening"]["feedback"]["rating"].is_null());
    let transition = f.advance(&correction)?;
    let practice_second = f.advance(&transition)?;
    assert_eq!(practice_second["opening"]["index"], 1);
    assert_eq!(
        f.send(&practice_second, json!({"kind":"leave"}))?,
        Value::Null
    );
    assert_eq!(f.schedules()?, after);
    assert!(f.next()?.is_null());
    Ok(())
}

#[test]
fn misses_have_an_independent_retry_and_correction_survives_reopen() -> Result<()> {
    for due in [vec![0, 3, 5], vec![1, 3, 5]] {
        let mut f = Fixture::new(&due)?;
        f.prepare()?;
        let v = f.next()?;
        assert_eq!(
            study_store::unanswered_card(&f.db)?.as_ref(),
            Some(&f.cards[0])
        );
        let before = f.schedules()?;
        let rejected = f.play(&v, "e2e5").unwrap_err();
        assert_eq!(
            rejected.downcast_ref::<Conflict>().unwrap().code(),
            "illegal_move"
        );
        assert_eq!(f.schedules()?, before);
        let intent = f.input(&v, json!({"kind":"play","movement":"d2d4"}));
        let correction = f.command_at(intent.clone(), f.now)?;
        assert_eq!(correction["opening"]["phase"], "correction");
        assert_eq!(correction["opening"]["feedback"]["rating"], "Again");
        assert_eq!(correction["opening"]["feedback"]["moves"], json!([]));
        assert_eq!(correction["opening"]["feedback"]["shown"], "e2e4");
        assert_eq!(
            correction["opening"]["reviews_remaining"],
            if due[0] == 0 { 2 } else { 3 }
        );
        let queued: i64 = f.db.query_row(
            "SELECT (SELECT count(*) FROM deck WHERE card_id=?1) +
                    (SELECT count(*) FROM repeat_obligation WHERE card_id=?1)",
            [&f.cards[0]],
            |r| r.get(0),
        )?;
        assert_eq!(queued, 1);
        f.db = db::Database::open(&f._files.path().join("opening.sqlite3"))?;
        assert_eq!(
            serde_json::to_value(study_store::current(&f.db)?)?,
            correction
        );
        let before = f.schedules()?;
        let continued = f.advance(&correction)?;
        let next = f.advance(&continued)?;
        assert_eq!(next["opening"]["index"], 1);
        assert_eq!(f.command_at(intent, f.now)?, correction);
        let rejected = f.send(&v, json!({"kind":"reveal"})).unwrap_err();
        assert_eq!(
            rejected.downcast_ref::<Conflict>().unwrap().code(),
            "answer_conflict"
        );
        assert_eq!(f.schedules()?, before);
        f.send(&next, json!({"kind":"leave"}))?;
        assert_eq!(
            f.db.query_row("SELECT count(*) FROM opening_review_claim", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        assert_eq!(f.schedules()?, before);
        assert_eq!(
            f.db.query_row(
                "SELECT count(*) FROM attempts WHERE card_id=?1",
                [&f.cards[0]],
                |r| r.get::<_, i64>(0)
            )?,
            1
        );
    }
    Ok(())
}

#[test]
fn abandon_and_rollover_keep_unvisited_work_and_exact_old_receipts() -> Result<()> {
    let mut f = Fixture::new(&[0, 1, 2, 3, 4, 5])?;
    f.prepare()?;
    let mut view = f.next()?;
    let mut original = None;
    for movement in ["e2e4", "g1f3"] {
        let intent = f.input(&view, json!({"kind":"play","movement":movement}));
        let accepted = f.command_at(intent.clone(), f.now)?;
        original = Some((intent, accepted.clone()));
        view = f.advance(&accepted)?;
    }
    let (intent, accepted) = original.unwrap();
    let tomorrow = f.now + 86_400;
    let before = f.schedules()?;
    let release = f.input(&view, json!({"kind":"leave"}));
    daily_store::prepare_test_day(&mut f.db, tomorrow)?;
    assert_eq!(f.command_at(release, tomorrow)?, Value::Null);
    assert_eq!(f.command_at(intent, tomorrow)?, accepted);
    assert_eq!(f.schedules()?, before);
    let day = daily_store::day_at(tomorrow)?;
    assert_eq!(
        f.db.query_row(
            "SELECT count(*) FROM opening_review_singleton WHERE day=?1",
            [&day],
            |r| r.get::<_, i64>(0)
        )?,
        4
    );
    assert_eq!(f.db.query_row(
        "SELECT count(*) FROM daily_due q JOIN daily_day d ON d.day=q.day
           AND d.due_head=q.generation WHERE d.day=?1 AND q.kind='opening'
           AND EXISTS(SELECT 1 FROM opening_review_singleton s WHERE s.day=q.day AND s.card=q.card_id)",
           [&day], |r| r.get::<_,i64>(0))?, 4);
    Ok(())
}

#[test]
fn accepted_mix_is_applied_before_the_real_again_fill() -> Result<()> {
    let mut f = Fixture::new(&[0, 1, 2, 3, 4, 5])?;
    f.db.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<9)
         INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
         SELECT 'due-'||i,'tactic','Due','white',?1,'due-'||i,'[\"e2e4\"]' FROM n",
        [chess::fen(&chess::position("")?)],
    )?;
    f.db.execute(
        "INSERT INTO learning SELECT id,2.0,4.0,?1,?2 FROM cards WHERE kind='tactic'",
        (f.now - 172_800, f.now - 20),
    )?;
    f.db.execute(
        "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
         VALUES('fresh','tactic','New','white',?1,'fresh','[\"e2e4\"]')",
        [chess::fen(&chess::position("")?)],
    )?;
    f.prepare()?;
    let key = daily_store::day_at(f.now)?;
    let view = f.next()?;
    assert_eq!(view["opening"]["reviews_remaining"], 6);
    let balance = (0..650_000)
        .step_by(1_000)
        .find(|&balance| {
            daily_plan::mix(&key, balance, 14, 1).0 == daily_plan::Group::Review
                && daily_plan::mix(
                    &key,
                    daily_plan::grouped_review_balance(balance, 15, 1),
                    14,
                    1,
                )
                .0 == daily_plan::Group::Introduction
        })
        .unwrap();
    f.db.execute(
        "UPDATE daily_day SET mix_balance=?2 WHERE day=?1",
        (&key, balance),
    )?;
    let missed = f.send(&view, json!({"kind":"reveal"}))?;
    assert!(missed["opening"]["feedback"]["repeat"]["Placed"].is_number());
    let first: String =
        f.db.query_row("SELECT card_id FROM deck ORDER BY slot LIMIT 1", [], |r| {
            r.get(0)
        })?;
    assert_eq!(first, "fresh");
    assert_eq!(
        f.db.query_row(
            "SELECT count(*) FROM deck WHERE card_id IN (SELECT card FROM opening_review_claim)",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        0
    );
    assert_eq!(
        f.db.query_row(
            "SELECT count(*) FROM daily_new WHERE card_id='fresh' AND day=?1 AND committed=1",
            [&key],
            |r| r.get::<_, i64>(0)
        )?,
        1
    );
    Ok(())
}

#[test]
fn external_again_conflicts_only_with_the_current_question() -> Result<()> {
    use crate::opening_miss::{self, Command, Prepared, Rejected};
    let mut f = Fixture::new(&[0, 1, 2, 3, 4, 5])?;
    f.prepare()?;
    let active = f.next()?;
    let event = |db: &mut Connection, card: &str, i: usize| -> Result<Command> {
        let prepared = opening_miss::preview(
            db,
            serde_json::from_value(json!({
                "dataset": db::dataset(db)?, "card_id": card,
                "request_id":format!("12345678-1234-1234-1234-{i:012}"),
                "source":{"kind":"manual","event_id":format!("87654321-1234-1234-1234-{i:012}")}
            }))?,
        )?;
        Ok(serde_json::from_value(prepared["command"].clone())?)
    };
    let submit = |db: &mut Connection, command: Command| -> Result<Value> {
        let Prepared::Apply(prepared) = command.prepare(db)? else {
            panic!("new event")
        };
        prepared.accept(db)
    };
    let current = event(&mut f.db, &f.cards[0], 1)?;
    let before = f.db.total_changes();
    let error = submit(&mut f.db, current).unwrap_err();
    assert!(matches!(error.downcast_ref(), Some(Rejected::ActiveStudy)));
    assert_eq!(f.db.total_changes(), before);
    let later = event(&mut f.db, &f.cards[1], 2)?;
    let receipt = submit(&mut f.db, later)?;
    assert_eq!(receipt["receipt"]["learning_effect"], "again");
    let projected = serde_json::to_value(study_store::current(&f.db)?)?;
    assert_eq!(projected["opening"]["reviews_remaining"], 5);
    let good = f.play(&active, "e2e4")?;
    let changed = f.advance(&good)?;
    assert_eq!(changed["opening"]["phase"], "changed");
    assert_eq!(changed["opening"]["reviews_remaining"], 0);
    f.send(&changed, json!({"kind":"leave"}))?;
    assert!(f.db.query_row(
        "SELECT EXISTS(SELECT 1 FROM deck WHERE card_id=?1) OR
                EXISTS(SELECT 1 FROM repeat_obligation WHERE card_id=?1)",
        [&f.cards[1]],
        |r| r.get::<_, bool>(0)
    )?);
    assert_eq!(
        f.db.query_row("SELECT count(*) FROM opening_review_claim", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    let mut practice = Fixture::with_route(&[0, 1], &OPENING[..3])?;
    practice.prepare()?;
    let first = practice.next()?;
    let accepted = practice.play(&first, "e2e4")?;
    let second = practice.advance(&accepted)?;
    let completed = practice.play(&second, "g1f3")?;
    practice.send(&completed, json!({"kind":"repeat"}))?;
    let current = event(&mut practice.db, &practice.cards[0], 3)?;
    let writes = practice.db.total_changes();
    let error = submit(&mut practice.db, current).unwrap_err();
    assert!(matches!(error.downcast_ref(), Some(Rejected::ActiveStudy)));
    assert_eq!(practice.db.total_changes(), writes);
    Ok(())
}

#[test]
fn addressed_commands_do_not_scale_with_unrelated_openings() -> Result<()> {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    fn measure(size: usize) -> Result<Vec<usize>> {
        let mut f = Fixture::new(&[0, 2, 4])?;
        f.prepare()?;
        // Inactive, unrelated cards and routes can accumulate independently.
        f.db.execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<?1)
             INSERT INTO cards(id,kind,title,color,fen,position_id,answers,opening_retired,repertoire_id)
             SELECT 'retired-'||i,'opening','Other','white',?2,'other-'||i,'[\"d2d4\"]',1,'unrelated' FROM n",
            (size, chess::fen(&chess::position("")?)),
        )?;
        f.db.execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<?1)
             INSERT INTO openings(id,repertoire_id,name,color,route,start_at,line_key,archived)
             SELECT 'other-'||i,'unrelated','Other','white','{\"fen\":\"\",\"moves\":[\"d2d4\"]}',0,'other-'||i,1 FROM n",
            [size],
        )?;
        // The fixture added archived rows with no authority to change the prepared result.
        f.db.execute(
            "UPDATE opening_review_head SET authoring=(SELECT authoring FROM daily_clock)",
            [],
        )?;
        f.db.flush_prepared_statement_cache();
        f.db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read {
                table_name: "cards",
                column_name: "title",
                ..
            } => Authorization::Deny,
            AuthAction::Read {
                table_name:
                    "games"
                    | "jobs"
                    | "opening_miss_receipts"
                    | "forecast_order_state"
                    | "maia_order"
                    | "authored_openings",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let counter = Arc::new(AtomicUsize::new(0));
        let visited = counter.clone();
        f.db.progress_handler(
            1,
            Some(move || {
                visited.fetch_add(1, Ordering::Relaxed);
                false
            }),
        );
        let initial = f.next()?;
        let next = counter.swap(0, Ordering::Relaxed);
        assert_eq!(initial["activity_mode"], "opening_line");
        let _ = study_store::current(&f.db)?;
        let current = counter.swap(0, Ordering::Relaxed);
        let _ = f.play(&initial, "e2e4")?;
        let answer = counter.load(Ordering::Relaxed);
        Ok(vec![next, current, answer])
    }
    let base = measure(100)?;
    let growth = measure(1000)?;
    eprintln!("Opening Next/Current/Answer SQLite VM steps: {base:?} vs {growth:?}");
    assert_eq!(base, growth);
    Ok(())
}

#[tokio::test]
#[ignore = "requires the built web UI, Node and local Playwright browsers"]
async fn mounted_desktop_and_private_opening_lines() -> Result<()> {
    use std::{future::IntoFuture, path::Path, sync::Arc};
    let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/dist");
    for (private, scenario, title) in [
        (false, "playback", ""),
        (true, "playback", ""),
        (false, "playback-fallback", ""),
        (true, "playback-fallback", ""),
        (false, "line", ""),
        (true, "line", ""),
        (false, "alternate-tail", ""),
        (true, "alternate-tail", ""),
        (false, "branch", ""),
        (true, "branch", ""),
        (false, "italian-branches", ""),
        (true, "italian-branches", ""),
        (false, "italian-branches-reversed", ""),
        (true, "italian-branches-reversed", ""),
        (false, "legacy-stop", ""),
        (true, "legacy-stop", ""),
        (true, "black-branch", ""),
        (true, "correction", ""),
        (true, "correction", "Original title"),
        (true, "correction", "Changed title"),
        (false, "correction", ""),
        (false, "practice", ""),
        (false, "unavailable", ""),
        (false, "recovered", ""),
        (false, "recovery-retry", ""),
        (false, "recovery-ack-retry", ""),
        (false, "recovery-ack-navigation", ""),
        (false, "leave-navigation", ""),
        (false, "leave-in-flight-remount", ""),
        (false, "leave-other-tab", ""),
        (false, "queued-next-other-tab", ""),
        (false, "stale-complete-other-tab", ""),
        (true, "teach", ""),
        (false, "teach-preparing", ""),
        (true, "teach-preparing", ""),
    ] {
        if std::env::var("TEMPO_OPENING_SCENARIO").is_ok_and(|selected| selected != scenario) {
            continue;
        }
        let mut fixture = match scenario {
            "branch" => branching_lines()?,
            "italian-branches" | "italian-branches-reversed" => italian_branches()?,
            "black-branch" => black_branching_lines()?,
            "line" => Fixture::new(&[1, 3, 5])?,
            "alternate-tail" | "legacy-stop" => Fixture::with_route(&[0], &OPENING[..6])?,
            "teach" | "teach-preparing" => Fixture::with_route(&[], &OPENING[..3])?,
            _ => Fixture::with_route(&[0, 1], &OPENING[..3])?,
        };
        if scenario == "unavailable" {
            fixture.db.execute(
                "UPDATE cards SET answers='[\"g1f3\",\"b1c3\"]' WHERE id=?1",
                [&fixture.cards[1]],
            )?;
        } else if scenario == "teach" {
            fixture
                .db
                .execute("DELETE FROM learning WHERE card_id=?1", [&fixture.cards[0]])?;
        } else if scenario == "teach-preparing" {
            fixture.db.execute(
                "DELETE FROM learning WHERE card_id IN (?1,?2)",
                (&fixture.cards[0], &fixture.cards[1]),
            )?;
        } else if scenario == "alternate-tail" {
            fixture.db.execute(
                r#"UPDATE cards SET answers='["e2e4","d2d4"]' WHERE id=?1"#,
                [&fixture.cards[0]],
            )?;
        }
        fixture.prepare()?;
        if matches!(scenario, "italian-branches" | "italian-branches-reversed") {
            order_italian_branches(&fixture, scenario == "italian-branches-reversed")?;
        } else if scenario == "legacy-stop" {
            fixture.legacy_full_route()?;
        }
        if scenario == "branch" {
            finish_first_branch(&mut fixture)?;
        } else if scenario == "black-branch" {
            finish_first_black_branch(&mut fixture)?;
        }
        if matches!(
            scenario,
            "correction"
                | "practice"
                | "recovered"
                | "recovery-retry"
                | "recovery-ack-retry"
                | "recovery-ack-navigation"
                | "leave-navigation"
                | "leave-in-flight-remount"
                | "leave-other-tab"
                | "queued-next-other-tab"
                | "stale-complete-other-tab"
        ) {
            let prompt = fixture.next()?;
            let prefix = fixture.play(&prompt, "e2e4")?;
            let final_prompt = fixture.advance(&prefix)?;
            assert_eq!(final_prompt["opening"]["role"], "scheduled");
            if scenario == "correction" {
                let route = chess::Route {
                    fen: String::new(),
                    moves: vec!["d2d4".into()],
                };
                let next = catalog::apply_tactic(
                    &fixture.db,
                    &catalog::prepare_tactic(catalog::TacticInput {
                        name: "Next tactic",
                        route: &route,
                        answers: &route.moves,
                        source: None,
                    })?,
                )?;
                fixture
                    .db
                    .execute("INSERT INTO deck(slot,card_id) VALUES (1,?1)", [&next])?;
            } else if scenario == "practice" {
                let complete = fixture.play(&final_prompt, "g1f3")?;
                let practice = fixture.send(&complete, json!({"kind":"repeat"}))?;
                fixture.send(&practice, json!({"kind":"reveal"}))?;
                fixture
                    .db
                    .execute("UPDATE prepared_queue_state SET ready=0", [])?;
            } else {
                fixture.play(&final_prompt, "g1f3")?;
            }
        }
        let database = fixture._files.path().join("opening.sqlite3");
        let app = Arc::new(crate::Runtime::new(
            database.clone(),
            crate::writer::Writer::start(fixture.db, None)?,
            Some(crate::uploads::Staging::start(&database)?),
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let (settings_origin, settings_server) = if private && scenario == "playback" {
            let desktop = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let local = desktop.local_addr()?;
            let router = crate::router(&assets, local.port(), app.clone());
            (
                format!("http://{local}"),
                Some(tokio::spawn(axum::serve(desktop, router).into_future())),
            )
        } else {
            (format!("http://{address}"), None)
        };
        let router = if private {
            let access = crate::private_web::Access::new(
                "https://lean.example.ts.net:10000",
                "owner@example.com",
            )?;
            crate::private_router(&assets, access, app)
        } else {
            crate::router(&assets, address.port(), app)
        };
        let server = tokio::spawn(axum::serve(listener, router).into_future());
        let result = tokio::process::Command::new("node")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/qualify_opening_line.cjs"))
            .arg(format!("http://{address}"))
            .arg(&database)
            .arg(if private { "private" } else { "desktop" })
            .arg(scenario)
            .arg(title)
            .arg(settings_origin)
            .status()
            .await?;
        server.abort();
        if let Some(server) = settings_server {
            server.abort();
        }
        assert!(
            result.success(),
            "Mounted Study failed for private={private}, scenario={scenario}, title={title:?}"
        );
    }
    Ok(())
}

#[test]
fn completed_line_practice_keeps_a_distinct_again_across_midnight() -> Result<()> {
    let mut f = Fixture::with_route(&[0, 1], &OPENING[..3])?;
    let now = f.now;
    f.prepare()?;
    let first = f.next()?;
    let missed = f.send(&first, json!({"kind":"reveal"}))?;
    let corrected = f.advance(&missed)?;
    let second = f.advance(&corrected)?;
    let completed = f.play(&second, "g1f3")?;
    let next_day = now + 86_400 * 2;
    // Keep the retry in the deck; the ordinary reviewed second position is
    // scheduled beyond this cutoff for this independent fixture.
    f.db.execute(
        "UPDATE learning SET due_at=?2 WHERE card_id=?1",
        (&f.cards[1], next_day + 86_400),
    )?;
    daily_store::prepare_test_day(&mut f.db, next_day)?;
    let queued = || {
        "SELECT EXISTS(SELECT 1 FROM deck WHERE card_id=?1)
        OR EXISTS(SELECT 1 FROM repeat_obligation WHERE card_id=?1)"
    };
    assert!(f.db.query_row(queued(), [&f.cards[0]], |row| row.get::<_, bool>(0))?);
    let practice = f.command_at(f.input(&completed, json!({"kind":"repeat"})), next_day)?;
    assert_eq!(practice["opening"]["practice"], true);
    let state = f.schedules()?;
    let rehearsed = f.command_at(f.input(&practice, json!({"kind":"reveal"})), next_day)?;
    assert!(rehearsed["opening"]["feedback"]["rating"].is_null());
    assert_eq!(f.schedules()?, state);
    assert!(f.db.query_row(queued(), [&f.cards[0]], |row| row.get::<_, bool>(0))?);
    Ok(())
}

#[test]
fn continuing_a_rehearsal_correction_records_the_actual_study_day() -> Result<()> {
    let mut f = Fixture::with_route(&[0, 1], &OPENING[..3])?;
    f.prepare()?;
    let first = f.next()?;
    let first = f.play(&first, "e2e4")?;
    let next = f.advance(&first)?;
    let finished = f.play(&next, "g1f3")?;
    let practice = f.send(&finished, json!({"kind":"repeat"}))?;
    let failed = f.send(&practice, json!({"kind":"reveal"}))?;
    let tomorrow = f.now + 86_400;
    let intent = f.input(&failed, json!({"kind":"play","movement":"e2e4"}));
    let schedules = f.schedules()?;
    f.command_at(intent.clone(), tomorrow)?;
    let next_key = daily_store::day_at(tomorrow)?;
    assert!(f.db.query_row(
        "SELECT EXISTS(SELECT 1 FROM opening_root_seen WHERE day=?1 AND identity=?2)",
        (&next_key, &f.cards[0]),
        |r| r.get::<_, bool>(0)
    )?);
    let writes = f.db.total_changes();
    f.command_at(intent, tomorrow + 1)?;
    assert_eq!(writes, f.db.total_changes());
    assert_eq!(schedules, f.schedules()?);
    Ok(())
}

#[test]
fn stale_dataset_cannot_issue_work_after_accepted_leave() -> Result<()> {
    let mut f = Fixture::new(&[0, 1])?;
    f.prepare()?;
    let view = f.next()?;
    f.send(&view, json!({"kind":"leave"}))?;
    f.db.execute("UPDATE metadata SET dataset='replacement'", [])?;
    let before = f.db.total_changes();
    let error = review::next(
        &mut f.db,
        study::Next {
            after: None,
            dataset: Some(f.dataset),
        },
    )
    .err()
    .expect("originating dataset must fence this Next");
    assert!(matches!(error.downcast_ref(), Some(Conflict::Dataset)));
    assert_eq!(f.db.total_changes(), before);
    assert!(study_store::current(&f.db)?.is_none());
    Ok(())
}

#[test]
fn receipt_failure_rolls_back_and_racing_delivery_has_one_outcome() -> Result<()> {
    use std::sync::{Arc, Barrier};
    let mut f = Fixture::new(&[0, 1, 2])?;
    f.prepare()?;
    let current = f.next()?;
    let before = f.schedules()?;
    f.db.execute_batch(
        "CREATE TRIGGER reject_receipt BEFORE INSERT ON opening_line_receipt
         BEGIN SELECT raise(ABORT, 'test receipt failure'); END;",
    )?;
    let play = f.input(&current, json!({"kind":"play","movement":"e2e4"}));
    assert!(f.command_at(play.clone(), f.now).is_err());
    assert_eq!(f.schedules()?, before);
    assert_eq!(serde_json::to_value(study_store::current(&f.db)?)?, current);
    assert_eq!(
        f.db.query_row("SELECT count(*) FROM opening_line_assessment", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    f.db.execute_batch("DROP TRIGGER reject_receipt")?;

    let leave = f.input(&current, json!({"kind":"leave"}));
    let barrier = Arc::new(Barrier::new(2));
    let database = f._files.path().join("opening.sqlite3");
    let outcomes = std::thread::scope(|scope| {
        let run = |payload| {
            let barrier = barrier.clone();
            let mut db = db::Database::open(&database)?;
            barrier.wait();
            command(&mut db, serde_json::from_value(payload)?, f.now)
        };
        let answer = scope.spawn(move || run(play));
        let cancel = scope.spawn(move || run(leave));
        [answer.join().unwrap(), cancel.join().unwrap()]
    });
    assert_eq!(outcomes.iter().filter(|reply| reply.is_ok()).count(), 1);
    assert!(
        outcomes
            .iter()
            .find_map(|reply| reply.as_ref().err())
            .unwrap()
            .is::<Conflict>()
    );
    let accepted = usize::from(outcomes[0].is_ok());
    assert_eq!(
        f.db.query_row("SELECT count(*) FROM opening_line_assessment", [], |r| {
            r.get::<_, usize>(0)
        })?,
        accepted
    );
    assert_eq!(
        f.schedules()?
            .iter()
            .zip(before)
            .filter(|(a, b)| *a != b)
            .count(),
        accepted
    );
    Ok(())
}

#[test]
fn committed_setup_omits_pending_original_moves_and_alternate_releases_untouched_work() -> Result<()>
{
    let mut f = Fixture::new(&[0, 2, 4])?;
    f.prepare()?;
    f.db.execute("INSERT INTO deck VALUES(1,?1)", [&f.cards[3]])?;
    let committed = f.next()?;
    assert_eq!(committed["activity_mode"], "single_answer");
    assert!(committed.get("lead_in").is_none());

    let mut f = Fixture::new(&[0, 2, 4])?;
    f.db.execute(
        "UPDATE cards SET answers='[\"e2e4\",\"d2d4\"]' WHERE id=?1",
        [&f.cards[0]],
    )?;
    f.prepare()?;
    let prompt = f.next()?;
    let intent = f.input(&prompt, json!({"kind":"play","movement":"d2d4"}));
    let accepted = f.command_at(intent.clone(), f.now)?;
    assert_eq!(accepted["opening"]["feedback"]["rating"], "Good");
    assert_eq!(accepted["opening"]["feedback"]["moves"], json!(["d2d4"]));
    assert_eq!(accepted["opening"]["phase"], "complete");
    assert!(
        accepted["opening"]["feedback"]
            .get("return_to_route")
            .is_none()
    );
    assert!(accepted["opening"].get("guide").is_none());
    assert_eq!(accepted["opening"]["prompts"], 1);
    assert_ne!(accepted["fen"], prompt["fen"]);
    assert_eq!(review::counts(&mut f.db)?.unwrap()["reviews"], 2);
    assert_eq!(
        f.db.query_row(
            "SELECT group_concat(movement) FROM
               (SELECT movement FROM opening_root_seen WHERE identity=?1 ORDER BY movement)",
            [&f.cards[0]],
            |r| r.get::<_, String>(0),
        )?,
        "d2d4"
    );
    let schedules = f.schedules()?;
    let writes = f.db.total_changes();
    assert_eq!(f.command_at(intent, f.now)?, accepted);
    assert_eq!(f.db.total_changes(), writes);
    f.send(&accepted, json!({"kind":"leave"}))?;
    assert_eq!(f.schedules()?, schedules);
    assert_eq!(
        f.db.query_row("SELECT count(*) FROM opening_review_claim", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    assert_eq!(f.next()?["activity_mode"], "single_answer");
    Ok(())
}

#[test]
fn resuming_an_alternate_records_only_the_saved_reply_on_the_new_day() -> Result<()> {
    for action in [
        json!({"kind":"play","movement":"e2e4"}),
        json!({"kind":"leave"}),
    ] {
        let mut f = Fixture::with_route(&[0], &OPENING[..4])?;
        f.db.execute(
            r#"UPDATE cards SET answers='["e2e4","d2d4"]' WHERE id=?1"#,
            [&f.cards[0]],
        )?;
        f.prepare()?;
        let prompt = f.legacy_full_route()?;
        let accepted = f.play(&prompt, "d2d4")?;
        assert_eq!(accepted["opening"]["feedback"]["rating"], "Good");
        let tomorrow = crate::learning::next_study_day(f.now)?.0;
        let intent = f.input(&accepted, action);
        let schedules = f.schedules()?;
        let view = f.command_at(intent.clone(), tomorrow)?;
        let writes = f.db.total_changes();
        assert_eq!(f.command_at(intent, tomorrow)?, view);
        assert_eq!(f.db.total_changes(), writes);
        assert_eq!(f.schedules()?, schedules);
        let seen = |at| -> Result<Vec<String>> {
            let mut query = f
                .db
                .prepare("SELECT movement FROM opening_root_seen WHERE day=?1 ORDER BY movement")?;
            Ok(query
                .query_map([daily_store::day_at(at)?], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?)
        };
        assert_eq!(seen(f.now)?, ["d2d4", "e2e4"]);
        assert_eq!(seen(tomorrow)?, ["e2e4"]);
        assert_eq!(
            f.db.query_row("SELECT count(*) FROM opening_route_completion", [], |r| r
                .get::<_, i64>(
                0
            ))?,
            0
        );
    }
    Ok(())
}

#[test]
fn leaving_an_alternate_correction_keeps_its_shown_reply_out_of_blind_recall() -> Result<()> {
    let mut f = Fixture::with_route(&[0, 1], &OPENING[..5])?;
    let repertoire: String = f.db.query_row(
        "SELECT repertoire_id FROM active_cards WHERE id=?1",
        [&f.cards[0]],
        |r| r.get(0),
    )?;
    catalog::apply_opening(
        &f.db,
        &catalog::prepare_opening(&catalog::OpeningInput {
            name: "A later branch".into(),
            color: "white".into(),
            start_at: 0,
            route: chess::Route {
                fen: String::new(),
                moves: ["e2e4", "c7c5", "g1f3", "d7d6", "d2d4"]
                    .map(str::to_owned)
                    .to_vec(),
            },
        })?,
        Some(&repertoire),
        false,
    )?;
    f.db.execute(
        "INSERT INTO learning
         SELECT c.id,3.0,5.0,?1,CASE c.answers WHEN json_array('d2d4') THEN ?2 ELSE ?3 END
         FROM active_cards c WHERE NOT EXISTS(SELECT 1 FROM learning l WHERE l.card_id=c.id)",
        (f.now - 172_800, f.now - 10, f.now + 86_400),
    )?;
    f.db.execute(
        r#"UPDATE cards SET answers='["e2e4","d2d4"]' WHERE id=?1"#,
        [&f.cards[0]],
    )?;
    f.prepare()?;
    let prompt = f.legacy_full_route()?;
    let accepted = f.play(&prompt, "d2d4")?;
    assert_eq!(accepted["opening"]["guide"], "e2e4");
    f.send(&accepted, json!({"kind":"leave"}))?;
    assert_eq!(
        f.db.query_row("SELECT count(*) FROM opening_route_completion", [], |r| r
            .get::<_, i64>(
            0
        ))?,
        0
    );

    let original = f.next()?;
    assert_eq!(original["activity_mode"], "single_answer");
    let attempt = original["attempt"].as_i64().unwrap();
    review::answer(
        &mut f.db,
        study::AnswerIntentV1 {
            dataset: f.dataset.clone(),
            attempt,
            action: AnswerAction::Play("g1f3".into()),
        },
    )?;
    let branch = serde_json::to_value(review::next(
        &mut f.db,
        study::Next {
            after: Some(attempt),
            dataset: Some(f.dataset.clone()),
        },
    )?)?;
    assert_eq!(branch["opening"]["index"], 0);
    assert_eq!(branch["opening"]["role"], "replay");
    let schedules = f.schedules()?;
    let replayed = f.send(&branch, json!({"kind":"replay"}))?;
    assert!(replayed["opening"]["feedback"]["rating"].is_null());
    assert_eq!(f.schedules()?, schedules);
    Ok(())
}

#[test]
fn captured_group_preparation_resumes_the_same_authoritative_plan_across_slices() -> Result<()> {
    use std::cell::Cell;
    let f = Fixture::new(&[0, 2, 4])?;
    let capture = || opening_review_store::capture(&f.db, 0, || false);
    let mut paused = capture()?;
    let mut slices = 0;
    let completed = loop {
        let checks = Cell::new(0);
        slices += 1;
        assert!(
            slices <= 12,
            "each slice must make durable-in-worker progress"
        );
        if let Some(draft) = paused.advance(|| {
            checks.set(checks.get() + 1);
            checks.get() > 1
        })? {
            break draft;
        }
        assert_eq!(checks.get(), 2);
    };
    assert!(slices > 1);
    let uninterrupted = capture()?.advance(|| false)?.unwrap();
    assert_eq!(completed.batches()?, uninterrupted.batches()?);
    Ok(())
}

#[test]
fn london_setup_and_two_guided_introductions_use_the_same_rooted_run() -> Result<()> {
    let files = tempfile::tempdir()?;
    let db = db::Database::init(&files.path().join("london.sqlite3"))?;
    let now = Utc::now().timestamp();
    let route = chess::Route {
        fen: String::new(),
        moves: [
            "d2d4", "d7d5", "c1f4", "g8f6", "g1f3", "c7c5", "e2e3", "b8c6",
        ]
        .map(str::to_owned)
        .to_vec(),
    };
    let prepared = |start_at, length| {
        catalog::prepare_opening(&catalog::OpeningInput {
            name: "London".into(),
            color: "black".into(),
            start_at,
            route: chess::Route {
                fen: route.fen.clone(),
                moves: route.moves[..length].to_vec(),
            },
        })
    };
    let repertoire = catalog::apply_opening(&db, &prepared(1, 4)?, None, false)?;
    catalog::apply_opening(&db, &prepared(3, 8)?, Some(&repertoire), false)?;
    let mut cards = Vec::new();
    for ply in [1, 3, 5, 7] {
        let id = chess::position_id(&chess::board_at(&route, ply)?);
        let card: String = db.query_row(
            "SELECT id FROM active_cards WHERE repertoire_id=?1 AND position_id=?2",
            (&repertoire, id),
            |r| r.get(0),
        )?;
        if ply < 5 {
            db.execute(
                "INSERT INTO learning VALUES(?1,3.0,5.0,?2,?3)",
                (&card, now - 172_800, now + 86_400),
            )?;
        }
        cards.push(card);
    }
    let dataset = db::dataset(&db)?;
    let mut f = Fixture {
        _files: files,
        db,
        dataset,
        cards,
        now,
    };
    f.prepare()?;
    let mut view = f.next()?;
    let run = view["opening"]["run"].clone();
    assert_eq!(view["opening"]["arrival"]["movement"], "d2d4");
    let initial = f.schedules()?;
    for (index, (movement, role)) in [
        ("d7d5", "recall"),
        ("g8f6", "recall"),
        ("c7c5", "teach"),
        ("b8c6", "teach"),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(view["opening"]["run"], run);
        assert_eq!(view["opening"]["index"], index);
        assert_eq!(view["opening"]["prompts"], 4);
        assert_eq!(view["opening"]["role"], role);
        if role == "teach" {
            assert_eq!(view["opening"]["guide"], movement);
            let charged: i64 =
                f.db.query_row("SELECT opening_charged FROM daily_day", [], |r| r.get(0))?;
            assert_eq!(charged, (index - 1) as i64);
        } else {
            assert!(view["opening"].get("guide").is_none());
        }
        let accepted = f.play(&view, movement)?;
        if role == "recall" {
            assert!(accepted["opening"]["feedback"]["rating"].is_null());
            assert_eq!(f.schedules()?, initial);
        } else {
            assert_eq!(accepted["opening"]["feedback"]["rating"], "Good");
        }
        if index < 3 {
            view = f.advance(&accepted)?;
        } else {
            assert_eq!(accepted["opening"]["phase"], "complete");
            assert_eq!(accepted["opening"]["feedback"]["moves"], json!(["b8c6"]));
        }
    }
    assert_eq!(f.schedules()?.len(), 4);
    Ok(())
}

#[test]
fn blind_setup_again_and_successful_same_day_retry_still_require_tomorrow() -> Result<()> {
    let mut f = Fixture::with_route(&[2], &OPENING[..5])?;
    f.prepare()?;
    let first = f.next()?;
    let miss = f.input(&first, json!({"kind":"play","movement":"d2d4"}));
    let missed = f.command_at(miss.clone(), f.now)?;
    assert_eq!(missed["opening"]["feedback"]["rating"], "Again");
    assert_eq!(missed["opening"]["guide"], "e2e4");
    let state = f.schedules()?;
    let writes = f.db.total_changes();
    assert_eq!(f.command_at(miss, f.now)?, missed);
    assert_eq!(f.db.total_changes(), writes);
    let corrected = f.play(&missed, "e2e4")?;
    assert_eq!(corrected["opening"]["index"], first["opening"]["index"]);
    assert_eq!(corrected["opening"]["feedback"]["rating"], "Again");
    assert_eq!(f.schedules()?, state);
    let other = f.advance(&corrected)?;
    let other = f.play(&other, "g1f3")?;
    let scheduled = f.advance(&other)?;
    let complete = f.play(&scheduled, "f1b5")?;
    assert_eq!(complete["opening"]["phase"], "complete");
    f.send(&complete, json!({"kind":"leave"}))?;
    let retry = f.next()?;
    assert_eq!(retry["activity_mode"], "single_answer");
    let result = review::answer(
        &mut f.db,
        study::AnswerIntentV1 {
            attempt: retry["attempt"].as_i64().unwrap(),
            dataset: f.dataset.clone(),
            action: AnswerAction::Play("e2e4".into()),
        },
    )?;
    assert_eq!(serde_json::to_value(result)?["rating"], "Good");
    let (due, day) = crate::learning::next_study_day(f.now)?;
    assert_eq!(f.db.query_row(
        "SELECT o.due_day,p.due_at FROM opening_next_study_day o JOIN prepared_queue p ON p.card_id=o.card
         WHERE o.card=?1", [&f.cards[0]], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
    )?, (day.clone(), due));
    daily_store::prepare_test_day(&mut f.db, due + 1)?;
    assert!(f.db.query_row(
        "SELECT EXISTS(SELECT 1 FROM daily_due q JOIN daily_day d ON (d.day,d.due_head)=(q.day,q.generation)
         WHERE q.day=?1 AND q.card_id=?2)", (&day, &f.cards[0]), |r| r.get::<_, bool>(0),
    )?);
    Ok(())
}

#[test]
fn early_review_stops_at_the_tested_move_without_a_tail_or_opponent_reply() -> Result<()> {
    let mut f = Fixture::with_route(&[0], &OPENING[..6])?;
    f.prepare()?;
    let before = f.schedules()?;
    let first = f.next()?;
    assert_eq!(first["opening"]["prompts"], 1);
    assert!(first["opening"].get("full_route").is_none());
    let accepted = f.play(&first, "e2e4")?;
    assert_eq!(accepted["opening"]["phase"], "complete");
    assert_eq!(accepted["opening"]["reviews_remaining"], 0);
    assert_eq!(accepted["opening"]["feedback"]["moves"], json!(["e2e4"]));
    assert_eq!(
        f.schedules()?
            .iter()
            .zip(before)
            .filter(|(a, b)| *a != b)
            .count(),
        1
    );
    assert_eq!(
        f.db.query_row(
            "SELECT count(*) FROM opening_root_seen WHERE identity IN (?1,?2)",
            (&f.cards[1], &f.cards[2]),
            |r| r.get::<_, i64>(0),
        )?,
        0
    );
    Ok(())
}

#[test]
fn unintroduced_suffixes_are_neither_prompted_nor_charged() -> Result<()> {
    let mut f = Fixture::with_route(&[1], &OPENING[..9])?;
    for card in &f.cards[2..] {
        f.db.execute("DELETE FROM learning WHERE card_id=?1", [card])?;
    }
    f.db.execute("UPDATE new_opening_settings SET opening_limit=0", [])?;
    f.prepare()?;
    let first = f.next()?;
    assert_eq!(first["opening"]["prompts"], 2);
    assert_eq!(first["opening"]["role"], "recall");
    let accepted = f.play(&first, "e2e4")?;
    let target = f.advance(&accepted)?;
    assert_eq!(target["opening"]["role"], "scheduled");
    let complete = f.play(&target, "g1f3")?;
    assert_eq!(complete["opening"]["phase"], "complete");
    assert_eq!(complete["opening"]["feedback"]["moves"], json!(["g1f3"]));
    assert_eq!(
        f.db.query_row("SELECT count(*) FROM learning", [], |r| r.get::<_, i64>(0))?,
        2
    );
    assert_eq!(
        f.db.query_row("SELECT opening_charged FROM daily_day", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    Ok(())
}

#[test]
fn an_unintroduced_prefix_uses_the_existing_direct_review_without_blind_setup() -> Result<()> {
    let mut f = Fixture::with_route(&[2], &OPENING[..5])?;
    f.db.execute("DELETE FROM learning WHERE card_id=?1", [&f.cards[0]])?;
    f.db.execute("UPDATE new_opening_settings SET opening_limit=0", [])?;
    f.prepare()?;
    let before = f.schedules()?;
    let selected = f.next()?;
    assert_eq!(selected["activity_mode"], "single_answer");
    assert_eq!(
        f.db.query_row(
            "SELECT card_id FROM attempts WHERE id=?1",
            [selected["attempt"].as_i64()],
            |r| r.get::<_, String>(0),
        )?,
        f.cards[2]
    );
    assert_eq!(f.schedules()?, before);
    assert_eq!(
        f.db.query_row("SELECT count(*) FROM opening_root_run", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    assert_eq!(
        f.db.query_row("SELECT opening_charged FROM daily_day", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    Ok(())
}

#[test]
fn retained_full_routes_stop_after_the_last_target_and_keep_exact_receipts() -> Result<()> {
    for movement in ["e2e4", "d2d4"] {
        let mut f = Fixture::with_route(&[0], &OPENING[..6])?;
        f.prepare()?;
        let first = f.legacy_full_route()?;
        assert_eq!(first["opening"]["full_route"], true);
        assert_eq!(first["opening"]["prompts"], 3);
        let intent = f.input(&first, json!({"kind":"play","movement":movement}));
        let result = f.command_at(intent.clone(), f.now)?;
        f.db = db::Database::open(&f._files.path().join("opening.sqlite3"))?;
        assert_eq!(serde_json::to_value(current(&f.db)?.unwrap())?, result);
        let writes = f.db.total_changes();
        assert_eq!(f.command_at(intent, f.now)?, result);
        assert_eq!(f.db.total_changes(), writes);
        let accepted = if movement == "d2d4" {
            assert_eq!(result["opening"]["feedback"]["rating"], "Again");
            f.play(&result, "e2e4")?
        } else {
            result
        };
        assert_eq!(accepted["opening"]["phase"], "accepted");
        let schedules = f.schedules()?;
        let advance = f.input(&accepted, json!({"kind":"advance"}));
        let stopped = f.command_at(advance.clone(), f.now)?;
        assert_eq!(stopped["opening"]["phase"], "changed");
        assert_eq!(stopped["opening"]["full_route"], true);
        assert_eq!(stopped["opening"]["prompts"], 3);
        assert_eq!(stopped["opening"]["index"], 0);
        assert_eq!(stopped["fen"], accepted["fen"]);
        assert_eq!(f.schedules()?, schedules);
        let writes = f.db.total_changes();
        assert_eq!(f.command_at(advance, f.now)?, stopped);
        assert_eq!(f.db.total_changes(), writes);
        assert_eq!(
            f.db.query_row("SELECT count(*) FROM opening_line_assessment", [], |r| r
                .get::<_, i64>(0))?,
            1
        );
        assert_eq!(
            f.db.query_row("SELECT count(*) FROM opening_review_claim", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
    }
    Ok(())
}

#[test]
fn retained_suffix_prompt_replays_the_predecessor_advance_before_leave() -> Result<()> {
    let mut f = Fixture::with_route(&[0], &OPENING[..6])?;
    f.prepare()?;
    let first = f.legacy_full_route()?;
    let accepted = f.play(&first, "e2e4")?;
    let schedules = f.schedules()?;
    let advance = f.input(&accepted, json!({"kind":"advance"}));

    // Reach the predecessor's continuation branch through real command
    // acceptance. The marker bypasses the new stop without changing the
    // intervening suffix prompt or the command's serialized receipt.
    let work: String =
        f.db.query_row("SELECT work FROM opening_root_run", [], |r| r.get(0))?;
    f.db.execute(
        r#"UPDATE opening_root_run SET work=json_set(work,'$."2"','scheduled')"#,
        [],
    )?;
    let receipt = command(&mut f.db, serde_json::from_value(advance.clone())?, f.now)?;
    f.db.execute("UPDATE opening_root_run SET work=?1", [&work])?;
    f.db = db::Database::open(&f._files.path().join("opening.sqlite3"))?;

    let suffix = &receipt["view"];
    assert_eq!(suffix["opening"]["phase"], "prompt");
    assert_eq!(suffix["opening"]["full_route"], true);
    assert_eq!(suffix["opening"]["index"], 1);
    assert_eq!(suffix["opening"]["prompts"], 3);
    assert_eq!(suffix["opening"]["role"], "recall");
    assert_eq!(suffix["fen"], accepted["fen"]);
    assert_eq!(&serde_json::to_value(current(&f.db)?.unwrap())?, suffix);
    let writes = f.db.total_changes();
    assert_eq!(
        command(&mut f.db, serde_json::from_value(advance)?, f.now)?,
        receipt
    );
    assert_eq!(f.db.total_changes(), writes);
    f.send(suffix, json!({"kind":"leave"}))?;
    assert!(current(&f.db)?.is_none());
    assert_eq!(f.schedules()?, schedules);
    assert_eq!(
        f.db.query_row("SELECT count(*) FROM opening_line_assessment", [], |r| r
            .get::<_, i64>(0))?,
        1
    );
    Ok(())
}

#[test]
fn schema_34_opening_run_replays_and_accepts_pending_commands_after_upgrade() -> Result<()> {
    let mut f = Fixture::with_route(&[0, 1], &OPENING[..6])?;
    f.prepare()?;
    f.next()?;
    f.db.execute_batch(
        "UPDATE opening_root_run SET prompts=2,full_route=0;
         UPDATE opening_review_head SET algorithm=2;",
    )?;
    let first = serde_json::to_value(current(&f.db)?.unwrap())?;
    assert!(first["opening"].get("full_route").is_none());
    let lost = f.input(&first, json!({"kind":"play","movement":"e2e4"}));
    let accepted = f.command_at(lost.clone(), f.now)?;
    let pending = f.input(&accepted, json!({"kind":"advance"}));
    let schedules = f.schedules()?;
    let database = f._files.path().join("opening.sqlite3");
    db::schema_34_fixture(&f.db)?;
    drop(f.db);
    db::Database::migrate_games(&database)?;
    f.db = db::Database::init(&database)?;

    assert_eq!(serde_json::to_value(current(&f.db)?.unwrap())?, accepted);
    let writes = f.db.total_changes();
    assert_eq!(f.command_at(lost, f.now)?, accepted);
    assert_eq!(f.db.total_changes(), writes);
    let second = f.command_at(pending.clone(), f.now)?;
    assert_eq!(f.command_at(pending, f.now)?, second);
    assert_eq!(f.schedules()?, schedules);
    let last = f.play(&second, "g1f3")?;
    assert_eq!(last["opening"]["phase"], "complete");
    assert!(last["opening"].get("full_route").is_none());
    assert_eq!(last["opening"]["feedback"]["moves"], json!(["g1f3"]));
    assert_eq!(
        f.db.query_row("SELECT count(*) FROM opening_route_completion", [], |r| r
            .get::<_, i64>(
            0
        ),)?,
        0
    );
    Ok(())
}

#[test]
fn a_blocked_later_target_keeps_the_earlier_review_bounded_and_its_own_work_due() -> Result<()> {
    let mut f = Fixture::with_route(&[0, 2], &OPENING[..5])?;
    f.db.execute(
        "UPDATE cards SET answers='[\"f1c4\"]' WHERE id=?1",
        [&f.cards[2]],
    )?;
    f.prepare()?;
    let first = f.next()?;
    assert_eq!(first["activity_mode"], "opening_line");
    assert_eq!(first["opening"]["prompts"], 1);
    let accepted = f.play(&first, "e2e4")?;
    assert_eq!(accepted["opening"]["phase"], "complete");
    f.send(&accepted, json!({"kind":"leave"}))?;
    let remaining = f.next()?;
    assert_eq!(remaining["activity_mode"], "single_answer");
    assert_eq!(
        f.db.query_row(
            "SELECT card_id FROM attempts WHERE id=?1",
            [remaining["attempt"].as_i64()],
            |r| r.get::<_, String>(0)
        )?,
        f.cards[2],
    );
    assert_eq!(review::counts(&mut f.db)?.unwrap()["reviews"], 1);
    Ok(())
}

#[test]
fn a_long_authored_route_keeps_one_run_through_multiple_due_windows() -> Result<()> {
    let files = tempfile::tempdir()?;
    let db = db::Database::init(&files.path().join("long.sqlite3"))?;
    let now = Utc::now().timestamp();
    let movements = [
        "a2a3", "a7a6", "b2b3", "b7b6", "c2c3", "c7c6", "d2d3", "d7d6", "e2e3", "e7e6", "f2f3",
        "f7f6", "g2g3", "g7g6", "h2h3", "h7h6", "a3a4", "a6a5", "b3b4", "b6b5", "c3c4", "c6c5",
        "d3d4", "d6d5", "e3e4", "e6e5", "f3f4",
    ];
    catalog::apply_opening(
        &db,
        &catalog::prepare_opening(&catalog::OpeningInput {
            name: "Long".into(),
            color: "white".into(),
            start_at: 0,
            route: chess::Route {
                fen: String::new(),
                moves: movements.map(str::to_owned).to_vec(),
            },
        })?,
        None,
        false,
    )?;
    db.execute(
        "INSERT INTO learning SELECT id,3,5,?1,?2 FROM active_cards",
        (now - 172_800, now - 1),
    )?;
    let dataset = db::dataset(&db)?;
    let mut f = Fixture {
        _files: files,
        db,
        dataset,
        cards: vec![],
        now,
    };
    f.prepare()?;
    let mut view = f.next()?;
    let run = view["opening"]["run"].clone();
    for (index, movement) in movements.into_iter().step_by(2).enumerate() {
        assert_eq!(view["opening"]["index"], index);
        assert_eq!(view["opening"]["role"], "scheduled");
        assert_eq!(view["opening"]["run"], run);
        let held: usize =
            f.db.query_row("SELECT count(*) FROM opening_review_claim", [], |r| {
                r.get(0)
            })?;
        assert!((1..=6).contains(&held));
        let accepted = f.play(&view, movement)?;
        if index < 13 {
            view = f.advance(&accepted)?;
        } else {
            assert_eq!(accepted["opening"]["phase"], "complete");
        }
    }
    assert_eq!(
        f.db.query_row("SELECT count(*) FROM opening_line_assessment", [], |r| {
            r.get::<_, usize>(0)
        })?,
        14
    );
    Ok(())
}

fn italian_branches() -> Result<Fixture> {
    let piano = [
        "e2e4", "e7e5", "g1f3", "b8c6", "f1c4", "f8c5", "c2c3", "g8f6", "d2d4", "e5d4", "c3d4",
    ];
    let knights = [
        "e2e4", "e7e5", "g1f3", "b8c6", "f1c4", "g8f6", "d2d3", "f8c5", "e1g1", "d7d6", "b1c3",
    ];
    let mut f = Fixture::with_route(&[3], &piano)?;
    for card in &f.cards[4..] {
        f.db.execute("DELETE FROM learning WHERE card_id=?1", [card])?;
    }
    let repertoire: String = f.db.query_row(
        "SELECT repertoire_id FROM cards WHERE id=?1",
        [&f.cards[0]],
        |r| r.get(0),
    )?;
    let route = chess::Route {
        fen: String::new(),
        moves: knights.map(str::to_owned).to_vec(),
    };
    catalog::apply_opening(
        &f.db,
        &catalog::prepare_opening(&catalog::OpeningInput {
            name: "Two Knights".into(),
            color: "white".into(),
            start_at: 0,
            route: route.clone(),
        })?,
        Some(&repertoire),
        false,
    )?;
    let target: String = f.db.query_row(
        "SELECT id FROM active_cards WHERE repertoire_id=?1 AND position_id=?2",
        (
            &repertoire,
            chess::position_id(&chess::board_at(&route, 6)?),
        ),
        |r| r.get(0),
    )?;
    f.db.execute(
        "INSERT INTO learning VALUES(?1,3,5,?2,?3)",
        (&target, f.now - 172_800, f.now - 1),
    )?;
    f.cards.push(target);
    // Saved continuations are deliberately unlearned and unselected today.
    f.db.execute("UPDATE new_opening_settings SET opening_limit=0", [])?;
    Ok(f)
}

fn order_italian_branches(f: &Fixture, two_knights_first: bool) -> Result<()> {
    let first_target = if two_knights_first {
        f.cards.last().expect("Two Knights target")
    } else {
        &f.cards[3]
    };
    f.db.execute(
        "UPDATE daily_due SET ordinal=ordinal+100 WHERE kind='opening'",
        [],
    )?;
    f.db.execute(
        "UPDATE daily_due SET ordinal=CASE card_id WHEN ?1 THEN 0 ELSE 1 END WHERE kind='opening'",
        [first_target],
    )?;
    Ok(())
}

#[test]
fn italian_branches_recall_the_prefix_once_and_stop_at_each_fourth_move() -> Result<()> {
    let mut f = italian_branches()?;
    f.prepare()?;
    order_italian_branches(&f, false)?;
    let initial = f.schedules()?;
    assert_eq!(initial.len(), 5);
    let mut view = f.next()?;
    let first_run = view["opening"]["run"].clone();
    for (index, movement) in ["e2e4", "g1f3", "f1c4", "c2c3"].into_iter().enumerate() {
        assert_eq!(view["opening"]["prompts"], 4);
        assert_eq!(view["opening"]["index"], index);
        assert_eq!(
            view["opening"]["role"],
            if index < 3 { "recall" } else { "scheduled" }
        );
        let accepted = f.play(&view, movement)?;
        if index < 3 {
            assert_eq!(f.schedules()?, initial);
            view = f.advance(&accepted)?;
        } else {
            assert_eq!(accepted["opening"]["phase"], "complete");
            assert_eq!(accepted["opening"]["feedback"]["moves"], json!(["c2c3"]));
            f.send(&accepted, json!({"kind":"leave"}))?;
        }
    }
    let after_first = f.schedules()?;
    view = f.next()?;
    assert_ne!(view["opening"]["run"], first_run);
    for (index, moves) in [["e2e4", "e7e5"], ["g1f3", "b8c6"], ["f1c4", "g8f6"]]
        .into_iter()
        .enumerate()
    {
        assert_eq!(view["opening"]["index"], index);
        assert_eq!(view["opening"]["role"], "replay");
        let replayed = f.send(&view, json!({"kind":"replay"}))?;
        assert_eq!(replayed["opening"]["feedback"]["moves"], json!(moves));
        assert_eq!(f.schedules()?, after_first);
        view = f.advance(&replayed)?;
    }
    assert_eq!(view["opening"]["index"], 3);
    assert_eq!(view["opening"]["role"], "scheduled");
    let completed = f.play(&view, "d2d3")?;
    assert_eq!(completed["opening"]["phase"], "complete");
    assert_eq!(completed["opening"]["feedback"]["moves"], json!(["d2d3"]));
    assert_eq!(
        f.schedules()?
            .iter()
            .zip(initial)
            .filter(|(a, b)| *a != b)
            .count(),
        2
    );
    assert_eq!(
        f.db.query_row("SELECT count(*) FROM opening_line_assessment", [], |r| r
            .get::<_, i64>(0))?,
        2
    );
    assert_eq!(
        f.db.query_row("SELECT opening_charged FROM daily_day", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    assert_eq!(
        f.db.query_row("SELECT count(*) FROM opening_route_completion", [], |r| r
            .get::<_, i64>(
            0
        ))?,
        0
    );
    Ok(())
}

#[test]
fn leaving_before_a_target_keeps_recalled_prefixes_for_later_branches_after_reopen() -> Result<()> {
    let mut f = italian_branches()?;
    f.prepare()?;
    order_italian_branches(&f, false)?;
    let mut view = f.next()?;
    for movement in ["e2e4", "g1f3", "f1c4"] {
        let accepted = f.play(&view, movement)?;
        if movement == "f1c4" {
            f.send(&accepted, json!({"kind":"leave"}))?;
        } else {
            view = f.advance(&accepted)?;
        }
    }
    assert_eq!(
        f.db.query_row("SELECT count(*) FROM opening_route_completion", [], |r| r
            .get::<_, i64>(
            0
        ))?,
        0
    );
    assert_eq!(
        f.db.query_row("SELECT count(*) FROM opening_line_assessment", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    f.db = db::Database::open(&f._files.path().join("opening.sqlite3"))?;
    // The untouched first obligation returns through its existing singleton path.
    let original = f.next()?;
    assert_eq!(original["activity_mode"], "single_answer");
    let attempt = original["attempt"].as_i64().unwrap();
    review::answer(
        &mut f.db,
        study::AnswerIntentV1 {
            attempt,
            dataset: f.dataset.clone(),
            action: AnswerAction::Play("c2c3".into()),
        },
    )?;
    view = serde_json::to_value(review::next(
        &mut f.db,
        study::Next {
            after: Some(attempt),
            dataset: Some(f.dataset.clone()),
        },
    )?)?;
    for index in 0..3 {
        assert_eq!(view["opening"]["index"], index);
        assert_eq!(view["opening"]["role"], "replay");
        let replayed = f.send(&view, json!({"kind":"replay"}))?;
        view = f.advance(&replayed)?;
    }
    assert_eq!(view["opening"]["role"], "scheduled");
    assert_eq!(f.play(&view, "d2d3")?["opening"]["phase"], "complete");
    Ok(())
}

fn branching_lines() -> Result<Fixture> {
    let files = tempfile::tempdir()?;
    let db = db::Database::init(&files.path().join("opening.sqlite3"))?;
    let now = Utc::now().timestamp();
    let first = ["d2d4", "d7d5", "g1f3", "g8f6", "c2c4", "e7e6", "b1c3"];
    let second = ["d2d4", "g8f6", "g1f3", "d7d5", "c2c4", "c7c6", "b1c3"];
    let plan = |moves: [&str; 7]| {
        catalog::prepare_opening(&catalog::OpeningInput {
            name: "Same display name".into(),
            color: "white".into(),
            start_at: 0,
            route: chess::Route {
                fen: String::new(),
                moves: moves.map(str::to_owned).to_vec(),
            },
        })
    };
    let repertoire = catalog::apply_opening(&db, &plan(first)?, None, false)?;
    catalog::apply_opening(&db, &plan(second)?, Some(&repertoire), false)?;
    assert_eq!(
        db.query_row("SELECT count(*) FROM active_cards", [], |r| r
            .get::<_, usize>(0))?,
        6
    );
    let alternate = chess::Route {
        fen: String::new(),
        moves: second.map(str::to_owned).to_vec(),
    };
    let known = chess::position_id(&chess::board_at(&alternate, 2)?);
    let shared = chess::position_id(&chess::board_at(&alternate, 4)?);
    let root = chess::position_id(&chess::position("")?);
    db.execute(
        "INSERT INTO learning SELECT id,3.0,5.0,?1,CASE position_id WHEN ?2 THEN ?3 WHEN ?4 THEN ?5 WHEN ?7 THEN ?3 ELSE ?6 END
         FROM active_cards",
        (now - 172_800, &known, now + 86_400, &shared, now - 60, now - 1, &root),
    )?;
    let dataset = db::dataset(&db)?;
    Ok(Fixture {
        _files: files,
        db,
        dataset,
        cards: vec![],
        now,
    })
}

fn finish_first_branch(f: &mut Fixture) -> Result<Value> {
    let mut view = f.next()?;
    let run = view["opening"]["run"].clone();
    assert_eq!(view["opening"]["role"], "recall");
    let state = f.schedules()?;
    let corrected = f.play(&view, "d2d4")?;
    assert_eq!(f.schedules()?, state);
    assert_eq!(
        corrected["opening"]["feedback"]["moves"],
        json!(["d2d4", "d7d5"])
    );
    view = f.advance(&corrected)?;
    for (index, movement) in ["g1f3", "c2c4", "b1c3"].into_iter().enumerate() {
        assert_eq!(view["opening"]["role"], "scheduled");
        let accepted = f.play(&view, movement)?;
        if index < 2 {
            view = f.advance(&accepted)?;
        } else {
            f.send(&accepted, json!({"kind":"leave"}))?;
        }
    }
    Ok(run)
}

#[test]
fn later_branch_replays_the_shared_prefix_and_transposition_without_new_grades() -> Result<()> {
    let mut f = branching_lines()?;
    f.prepare()?;
    let run = finish_first_branch(&mut f)?;
    let mut view = f.next()?;
    assert_ne!(view["opening"]["run"], run);
    assert_eq!(view["opening"]["index"], 0);
    assert_eq!(view["opening"]["role"], "replay");
    let replayed = f.send(&view, json!({"kind":"replay"}))?;
    assert_eq!(
        replayed["opening"]["feedback"]["moves"],
        json!(["d2d4", "g8f6"])
    );
    view = f.advance(&replayed)?;
    assert_eq!(view["opening"]["role"], "recall");
    let correct = f.play(&view, "g1f3")?;
    view = f.advance(&correct)?;
    assert_eq!(view["opening"]["role"], "replay");
    let shared = chess::position_id(&chess::position(view["fen"].as_str().unwrap())?);
    let transposed = f.send(&view, json!({"kind":"replay"}))?;
    assert!(transposed["opening"]["feedback"]["rating"].is_null());
    view = f.advance(&transposed)?;
    assert_eq!(view["opening"]["role"], "scheduled");
    let complete = f.play(&view, "b1c3")?;
    assert_eq!(complete["opening"]["phase"], "complete");
    assert_eq!(
        f.db.query_row(
            "SELECT count(*) FROM opening_line_assessment a JOIN attempts t ON t.id=a.attempt
         JOIN cards c ON c.id=t.card_id WHERE c.position_id=?1",
            [&shared],
            |r| r.get::<_, usize>(0),
        )?,
        1
    );
    assert_eq!(f.schedules()?.len(), 6);
    Ok(())
}

#[test]
fn previous_day_exposure_cannot_skip_the_first_context_move() -> Result<()> {
    let mut f = branching_lines()?;
    f.prepare()?;
    finish_first_branch(&mut f)?;
    f.db.execute("UPDATE opening_root_seen SET day=date(day,'-1 day')", [])?;
    let later = f.next()?;
    assert_eq!(later["opening"]["index"], 0);
    assert_eq!(later["opening"]["role"], "recall");
    let played = f.play(&later, "d2d4")?;
    assert_eq!(
        played["opening"]["feedback"]["moves"],
        json!(["d2d4", "g8f6"])
    );
    Ok(())
}

fn black_branching_lines() -> Result<Fixture> {
    let files = tempfile::tempdir()?;
    let db = db::Database::init(&files.path().join("opening.sqlite3"))?;
    let now = Utc::now().timestamp();
    let save = |moves: [&str; 4], fen: String, destination: Option<&str>| {
        catalog::apply_opening(
            &db,
            &catalog::prepare_opening(&catalog::OpeningInput {
                name: "Black variants".into(),
                color: "black".into(),
                start_at: 1,
                route: chess::Route {
                    fen,
                    moves: moves.map(str::to_owned).to_vec(),
                },
            })?,
            destination,
            false,
        )
    };
    let repertoire = save(["e2e4", "e7e5", "g1f3", "b8c6"], String::new(), None)?;
    let different_counters = chess::fen(&chess::position("")?).replace("0 1", "2 3");
    save(
        ["e2e4", "e7e5", "f1c4", "g8f6"],
        different_counters,
        Some(&repertoire),
    )?;
    db.execute(
        "INSERT INTO learning SELECT id,3.0,5.0,?1,
            CASE answers WHEN '[\"e7e5\"]' THEN ?4 WHEN '[\"b8c6\"]' THEN ?2 ELSE ?3 END FROM active_cards",
        (now - 172_800, now - 60, now - 1, now + 86_400),
    )?;
    let dataset = db::dataset(&db)?;
    Ok(Fixture {
        _files: files,
        db,
        cards: vec![],
        now,
        dataset,
    })
}

fn finish_first_black_branch(f: &mut Fixture) -> Result<String> {
    let first = f.next()?;
    assert_eq!(first["opening"]["arrival"]["movement"], "e2e4");
    let accepted = f.play(&first, "e7e5")?;
    let due = f.advance(&accepted)?;
    let completed = f.play(&due, "b8c6")?;
    assert_eq!(completed["opening"]["phase"], "complete");
    f.send(&completed, json!({"kind":"leave"}))?;
    Ok(first["fen"].as_str().unwrap().to_owned())
}

#[test]
fn black_replays_the_known_reply_before_the_new_opponent_branch() -> Result<()> {
    let mut f = black_branching_lines()?;
    f.prepare()?;
    let first_fen = finish_first_black_branch(&mut f)?;
    let later = f.next()?;
    assert_eq!(later["opening"]["index"], 0);
    assert_eq!(later["opening"]["role"], "replay");
    assert_eq!(
        chess::position_id(&chess::position(later["fen"].as_str().unwrap())?),
        chess::position_id(&chess::position(&first_fen)?),
    );
    assert_eq!(later["opening"]["arrival"]["movement"], "e2e4");
    let accepted = f.send(&later, json!({"kind":"replay"}))?;
    assert_eq!(
        accepted["opening"]["feedback"]["moves"],
        json!(["e7e5", "f1c4"])
    );
    let due = f.advance(&accepted)?;
    assert_eq!(due["opening"]["role"], "scheduled");
    assert_eq!(f.play(&due, "g8f6")?["opening"]["phase"], "complete");
    Ok(())
}

#[test]
fn same_day_exposure_cannot_skip_a_scheduled_target() -> Result<()> {
    let mut f = Fixture::with_route(&[0], &OPENING[..6])?;
    f.prepare()?;
    f.db.execute(
        "INSERT INTO opening_root_seen
         SELECT d.day,p.card_id,p.availability_version,'e2e4'
         FROM daily_day d CROSS JOIN prepared_queue p WHERE p.card_id=?1",
        [&f.cards[0]],
    )?;
    let view = f.next()?;
    assert_eq!(view["opening"]["index"], 0);
    assert_eq!(view["opening"]["role"], "scheduled");
    assert_eq!(
        f.play(&view, "e2e4")?["opening"]["feedback"]["rating"],
        "Good"
    );
    Ok(())
}

#[test]
fn one_position_line_can_repeat_without_reopening_learning() -> Result<()> {
    let files = tempfile::tempdir()?;
    let db = db::Database::init(&files.path().join("singleton.sqlite3"))?;
    let now = Utc::now().timestamp();
    catalog::apply_opening(
        &db,
        &catalog::prepare_opening(&catalog::OpeningInput {
            name: "First move".into(),
            color: "white".into(),
            start_at: 0,
            route: chess::Route {
                fen: String::new(),
                moves: vec!["d2d4".into()],
            },
        })?,
        None,
        false,
    )?;
    let dataset = db::dataset(&db)?;
    let mut f = Fixture {
        _files: files,
        db,
        dataset,
        cards: vec![],
        now,
    };
    f.prepare()?;
    let prompt = f.next()?;
    assert_eq!(prompt["opening"]["guide"], "d2d4");
    let complete = f.play(&prompt, "d2d4")?;
    let state = f.schedules()?;
    let practice = f.send(&complete, json!({"kind":"repeat"}))?;
    assert_eq!(practice["opening"]["prompts"], 1);
    assert_eq!(practice["opening"]["role"], "rehearsal");
    let complete = f.play(&practice, "d2d4")?;
    assert_eq!(complete["opening"]["phase"], "complete");
    assert!(complete["opening"]["feedback"]["rating"].is_null());
    assert_eq!(f.schedules()?, state);
    Ok(())
}

#[test]
fn retained_exact_reply_does_not_hide_another_reply_on_the_same_card() -> Result<()> {
    let mut f = Fixture::new(&[1])?;
    f.db.execute(
        "UPDATE cards SET answers='[\"e2e4\",\"d2d4\"]' WHERE id=?1",
        [&f.cards[0]],
    )?;
    f.prepare()?;
    let (repertoire, line, color, encoded): (String, String, String, String) = f.db.query_row(
        "SELECT r.repertoire,r.line,r.color,s.fact FROM opening_root_route r
         JOIN opening_root_step s USING(day,generation,route) WHERE s.ordinal=0",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let fact: crate::opening_review_plan::Fact = serde_json::from_str(&encoded)?;
    let legacy = Segment {
        repertoire,
        line,
        color,
        start_at: 0,
        steps: vec![fact.step],
    };
    let day = daily_store::day_at(f.now)?;
    let mut retained = insert_run(&f.db, &day, legacy, false)?;
    retained.role = Some(Role::Recall);
    persist(&f.db, &retained)?;
    let legacy_view = serde_json::to_value(current(&f.db)?.unwrap())?;
    assert!(legacy_view["opening"].get("rooted").is_none());
    let accepted = f.play(&legacy_view, "d2d4")?;
    assert_eq!(accepted["opening"]["phase"], "complete");
    f.send(&accepted, json!({"kind":"leave"}))?;
    let rooted = f.next()?;
    assert_eq!(rooted["opening"]["role"], "recall");
    let miss = f.play(&rooted, "c2c4")?;
    assert_eq!(miss["opening"]["feedback"]["rating"], "Again");
    assert_eq!(miss["opening"]["guide"], "e2e4");
    assert!(f.db.query_row(
        "SELECT EXISTS(SELECT 1 FROM opening_next_study_day WHERE card=?1)",
        [&f.cards[0]],
        |r| r.get::<_, bool>(0),
    )?);
    Ok(())
}

#[test]
fn direct_answer_replays_the_exact_exposed_reply_in_later_context() -> Result<()> {
    let mut f = Fixture::new(&[1])?;
    f.db.execute(
        "UPDATE cards SET answers='[\"e2e4\",\"d2d4\"]' WHERE id=?1",
        [&f.cards[0]],
    )?;
    f.prepare()?;
    study_store::issue_at(&f.db, Some((&f.cards[0], "opening")), f.now)?;
    let first = study_store::current(&f.db)?.unwrap();
    let direct = review::answer(
        &mut f.db,
        study::AnswerIntentV1 {
            dataset: f.dataset.clone(),
            attempt: first.attempt,
            action: AnswerAction::Play("d2d4".into()),
        },
    )?;
    assert_eq!(
        serde_json::to_value(direct)?["answers"],
        json!(["e2e4", "d2d4"])
    );
    let rooted = serde_json::to_value(review::next(
        &mut f.db,
        study::Next {
            after: Some(first.attempt),
            dataset: Some(f.dataset.clone()),
        },
    )?)?;
    assert_eq!(rooted["opening"]["role"], "replay");
    assert_eq!(rooted["opening"]["index"], 0);
    let played = f.send(&rooted, json!({"kind":"replay"}))?;
    assert_eq!(
        played["opening"]["feedback"]["moves"],
        json!(["e2e4", "e7e5"])
    );
    assert!(played["opening"]["feedback"]["rating"].is_null());
    Ok(())
}

#[test]
fn guided_reply_and_accepted_alternate_are_both_presented() -> Result<()> {
    let mut f = Fixture::new(&[])?;
    f.db.execute("DELETE FROM learning WHERE card_id=?1", [&f.cards[0]])?;
    f.db.execute(
        "UPDATE cards SET answers='[\"e2e4\",\"d2d4\"]' WHERE id=?1",
        [&f.cards[0]],
    )?;
    f.prepare()?;
    // The normal authoring planner admits singleton replies. Model a retained
    // selected slot with multiple accepted answers to exercise the issued wire.
    f.db.execute(
        "INSERT INTO daily_new(day,card_id,kind,ordinal,availability_version,parents,waiting,committed,generation)
         SELECT d.day,p.card_id,'opening',0,p.availability_version,'[]',0,0,d.opening_new_head
         FROM daily_day d CROSS JOIN prepared_queue p WHERE p.card_id=?1",
        [&f.cards[0]],
    )?;
    let teach = f.next()?;
    assert_eq!(teach["opening"]["role"], "teach");
    assert_eq!(teach["opening"]["guide"], "e2e4");
    let day = daily_store::day_at(f.now)?;
    let card = f.cards[0].clone();
    let visible = |db: &Connection| -> Result<Vec<String>> {
        let mut q = db.prepare(
            "SELECT movement FROM opening_root_seen WHERE day=?1 AND identity=?2 ORDER BY movement",
        )?;
        Ok(q.query_map((&day, &card), |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    };
    assert_eq!(visible(&f.db)?, ["e2e4"]);
    let complete = f.play(&teach, "d2d4")?;
    assert_eq!(complete["opening"]["feedback"]["rating"], "Good");
    assert_eq!(visible(&f.db)?, ["d2d4", "e2e4"]);
    Ok(())
}
