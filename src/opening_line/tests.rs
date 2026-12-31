use super::*;
use crate::catalog;
use rusqlite::{
    TransactionBehavior::Immediate,
    hooks::{AuthAction, AuthContext, Authorization},
};
use serde_json::json;

const GP: [&str; 7] = ["e2e4", "e7e5", "g1f3", "b8c6", "f1c4", "f8c5", "c2c3"];
const TK: [&str; 7] = ["e2e4", "e7e5", "g1f3", "b8c6", "f1c4", "g8f6", "d2d3"];

/// Real SQLite with the adapter's owned schema and content/Learning facts.
/// There are deliberately no selection, generation, or reservation tables.
struct Fixture {
    db: Connection,
    now: i64,
    work: i64,
}

fn assess(db: &Connection, assessment: &Assessment, now: i64) -> Result<study::RepeatDisposition> {
    let schedule = learning::schedule(
        assessment.rating,
        db::prior_review(db, &assessment.card)?,
        now,
        learning::Retention::try_from(97).unwrap(),
    )?;
    db::save_review(db, &assessment.card, now, schedule)?;
    Ok(study::RepeatDisposition::None)
}

impl Fixture {
    fn new() -> Result<Self> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("PRAGMA foreign_keys=ON;
            CREATE TABLE metadata(dataset TEXT PRIMARY KEY) STRICT;
            INSERT INTO metadata VALUES('opening-test');
            CREATE TABLE study(singleton INTEGER PRIMARY KEY,comparison INTEGER) STRICT;
            INSERT INTO study VALUES(1,NULL);
            CREATE TABLE cards(id TEXT PRIMARY KEY,kind TEXT NOT NULL,title TEXT NOT NULL,color TEXT NOT NULL,
                fen TEXT NOT NULL,position_id TEXT NOT NULL,repertoire_id TEXT NOT NULL,
                answer_version TEXT NOT NULL,answers TEXT NOT NULL,context TEXT,active INTEGER NOT NULL DEFAULT 1,
                epoch INTEGER NOT NULL DEFAULT 0, study_label ANY, published_context TEXT) STRICT;
            CREATE UNIQUE INDEX opening_fact ON cards(repertoire_id,position_id) WHERE active=1;
            CREATE VIEW active_cards AS SELECT * FROM cards WHERE active=1;
            CREATE VIEW opening_catalog_head AS
                SELECT DISTINCT repertoire_id AS repertoire,color,0 AS generation FROM cards;
            CREATE VIEW opening_catalog_reply AS
                SELECT repertoire_id AS repertoire,color,0 AS generation,id AS card,epoch,
                    position_id AS position,1-active AS quarantined,published_context AS context FROM cards;
            CREATE VIEW current_opening_catalog_reply AS
                SELECT id AS card,epoch,study_label FROM active_cards WHERE kind='opening';
            CREATE VIEW active_opening_position AS
                SELECT repertoire_id,color,position_id,id,answer_version,answers FROM active_cards WHERE kind='opening';
            CREATE TABLE learning(card_id TEXT PRIMARY KEY REFERENCES cards(id),stability REAL NOT NULL,
                difficulty REAL NOT NULL,last_at INTEGER NOT NULL,due_at INTEGER NOT NULL) STRICT;
            CREATE TABLE repertoire_choices(repertoire_id TEXT,color TEXT,example_line TEXT NOT NULL,
                PRIMARY KEY(repertoire_id,color)) WITHOUT ROWID, STRICT;
            INSERT INTO repertoire_choices(repertoire_id,color,example_line) VALUES('italian','white','Italian repertoire');
            CREATE TABLE attempts(id INTEGER PRIMARY KEY,card_id TEXT NOT NULL REFERENCES cards(id),
                issued_answers TEXT,submission TEXT,result TEXT,assessment_kind TEXT NOT NULL DEFAULT 'review') STRICT;
            CREATE TABLE opening_line_run(id INTEGER PRIMARY KEY) STRICT;
            CREATE TABLE opening_line_receipt(run INTEGER,revision INTEGER,action TEXT,reply TEXT) STRICT;")?;
        db.execute_batch(crate::db::STUDY_SUMMARY_BUCKET)?;
        db.execute_batch(include_str!("../opening_session.sql"))?;
        db.execute_batch(include_str!("../opening_study_play.sql"))?;
        db.execute_batch(
            "ALTER TABLE opening_session_run ADD COLUMN issued_repertoire_label TEXT;",
        )?;
        db.execute_batch(include_str!("../study_repertoire_labels.sql"))?;
        db.execute_batch("DROP TABLE opening_line_receipt; DROP TABLE opening_line_run;")?;
        Ok(Self {
            db,
            now: 1_796_126_400,
            work: 0,
        })
    }

    fn route(&mut self, moves: &[&str]) -> Result<Vec<String>> {
        let mut board = chess::position("")?;
        let mut prefix = chess::Route {
            fen: chess::fen(&board),
            moves: Vec::new(),
        };
        let mut cards = Vec::new();
        for movement in moves {
            if chess::color_name(board.turn()) == "white" {
                let position = chess::position_id(&board);
                let card = chess::id(&["italian", &position]);
                self.db.execute(
                    "INSERT OR IGNORE INTO cards(id,kind,title,color,fen,position_id,repertoire_id,answer_version,answers,context)
                     VALUES(?1,'opening','Italian','white',?2,?3,'italian',?4,?5,?6)",
                    (&card,chess::fen(&board),position,chess::id(&[movement]),
                        serde_json::to_string(&vec![movement])?,serde_json::to_string(&prefix)?),
                )?;
                self.db.execute(
                    "INSERT OR IGNORE INTO learning VALUES(?1,3.0,5.0,?2,?3)",
                    (&card, self.now - 172_800, self.now + 86_400),
                )?;
                cards.push(card);
            }
            let parsed = chess::parse_move(&board, movement)?;
            board.play_unchecked(parsed);
            prefix.moves.push((*movement).to_owned());
        }
        Ok(cards)
    }

    fn start(&mut self, card: &str) -> Result<Value> {
        self.work += 1;
        let tx = self.db.transaction_with_behavior(Immediate)?;
        let view = serde_json::to_value(start(&tx, card, self.work, self.now)?)?;
        tx.commit()?;
        Ok(view)
    }

    fn input(&self, view: &Value, action: Value) -> Value {
        json!({"dataset":"opening-test","run":view["opening"]["run"],
            "revision":view["opening"]["revision"],"action":action})
    }

    fn command(&mut self, input: Value) -> Result<Applied> {
        let tx = self.db.transaction_with_behavior(Immediate)?;
        let applied = match apply(&tx, serde_json::from_value(input)?, self.now, None)? {
            Transition::Replay(command) => Applied {
                reply: retained_reply(&tx, &command)?,
                finished: None,
            },
            Transition::Pending(pending) => {
                let repeat = pending
                    .assessment
                    .as_ref()
                    .map(|assessment| assess(&tx, assessment, self.now))
                    .transpose()?;
                finalize(&tx, pending, repeat)?
            }
        };
        tx.commit()?;
        Ok(applied)
    }

    fn send(&mut self, view: &Value, action: Value) -> Result<Value> {
        Ok(self.command(self.input(view, action))?.reply["view"].clone())
    }

    fn play(&mut self, view: &Value, movement: &str) -> Result<Value> {
        self.send(view, json!({"kind":"play","movement":movement}))
    }

    fn advance(&mut self, view: &Value) -> Result<Value> {
        self.send(view, json!({"kind":"advance"}))
    }

    fn prefix(&mut self, mut view: Value, automatic: bool) -> Result<Value> {
        for movement in ["e2e4", "g1f3", "f1c4"] {
            assert_eq!(
                view["opening"]["role"],
                if automatic { "replay" } else { "recall" }
            );
            let accepted = if automatic {
                self.send(&view, json!({"kind":"replay"}))?
            } else {
                self.play(&view, movement)?
            };
            assert_eq!(accepted["opening"]["phase"], "accepted");
            assert!(accepted["opening"]["feedback"]["rating"].is_null());
            assert!(accepted["opening"]["assessment"].is_null());
            view = self.advance(&accepted)?;
        }
        Ok(view)
    }

    fn schedules(&self) -> Result<Vec<(String, i64, i64)>> {
        Ok(self
            .db
            .prepare("SELECT card_id,last_at,due_at FROM learning ORDER BY card_id")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    fn assessments(&self) -> Result<i64> {
        Ok(self.db.query_row(
            "SELECT count(*) FROM attempts WHERE result IS NOT NULL",
            [],
            |r| r.get(0),
        )?)
    }

    fn count(&self, table: &str) -> Result<i64> {
        Ok(self
            .db
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))?)
    }
}

#[test]
fn italian_targets_in_both_orders_recall_shared_prefix_once_and_stop_at_target() -> Result<()> {
    for reverse in [false, true] {
        let mut f = Fixture::new()?;
        let gp = f.route(&GP)?;
        let tk = f.route(&TK)?;
        let before = f.schedules()?;
        let (first, second, answer1, answer2) = if reverse {
            (&tk, &gp, "d2d3", "c2c3")
        } else {
            (&gp, &tk, "c2c3", "d2d3")
        };
        let first_view = f.start(&first[3])?;
        assert_eq!(first_view["opening"]["prompts"], 4);
        assert_eq!(f.count("opening_session_coverage")?, 0);
        assert_eq!(f.schedules()?, before);
        let current_writes = f.db.total_changes();
        let _ = current_at(&f.db, f.now)?;
        assert_eq!(f.db.total_changes(), current_writes);
        let prompt = f.prefix(first_view, false)?;
        assert_eq!(prompt["opening"]["role"], "scheduled");
        assert_eq!(
            f.schedules()?,
            before,
            "incidental success must never be Good"
        );
        let complete = f.play(&prompt, answer1)?;
        assert_eq!(complete["opening"]["phase"], "complete");
        assert_eq!(complete["opening"]["feedback"]["moves"], json!([answer1]));
        assert_eq!(complete["opening"]["feedback"]["rating"], "Good");
        f.send(&complete, json!({"kind":"leave"}))?;
        let second_view = f.start(&second[3])?;
        let prompt = f.prefix(second_view, true)?;
        assert_eq!(prompt["opening"]["role"], "scheduled");
        let complete = f.play(&prompt, answer2)?;
        assert_eq!(complete["opening"]["phase"], "complete");
        assert_eq!(complete["opening"]["feedback"]["moves"], json!([answer2]));
        assert_eq!(f.assessments()?, 2);
        f.send(&complete, json!({"kind":"leave"}))?;
        f.now += 86_400;
        let tomorrow = f.start(&first[3])?;
        assert_eq!(tomorrow["opening"]["role"], "recall");
    }
    Ok(())
}

#[test]
fn accepted_miss_handoff_survives_day_rollover_or_authored_reply_withdrawal() -> Result<()> {
    for (change, target_miss) in ["rollover", "withdraw_target", "republish", "withdraw_step", "accept_move"]
        .into_iter().flat_map(|change| [false, true].map(|target| (change, target)))
    {
        let mut f = Fixture::new()?;
        f.now = chrono::Utc::now().timestamp() - 86_400;
        let cards = f.route(&GP)?;
        let prompt = f.start(&cards[3])?;
        let (prompt, index, correction, moves) = if target_miss {
            (f.prefix(prompt, false)?, 3, "c2c3", json!(["c2c3"]))
        } else {
            (prompt, 0, "e2e4", json!(["e2e4", "e7e5"]))
        };
        let miss = f.input(&prompt, json!({"kind": "play", "movement": "d2d4"}));
        let accepted = f.command(miss.clone())?;
        assert_eq!(
            accepted.reply["view"]["opening"]["feedback"]["rating"],
            "Again"
        );
        f.db.execute_batch(include_str!("../mistake_notes.sql"))?;
        let step_card = &cards[index];
        match change {
            "rollover" => f.now += 86_400,
            "withdraw_target" => {
                f.db.execute("UPDATE cards SET active=0 WHERE id=?1", [&cards[3]])?;
            }
            "republish" => {
                f.db.execute("UPDATE cards SET epoch=epoch+1 WHERE id=?1", [step_card])?;
            }
            "withdraw_step" => {
                f.db.execute("UPDATE cards SET active=0 WHERE id=?1", [step_card])?;
            }
            "accept_move" => {
                f.db.execute("UPDATE cards SET answers='[\"d2d4\"]' WHERE id=?1", [step_card])?;
            }
            _ => unreachable!(),
        }
        let writes = f.db.total_changes();
        let retained =
            serde_json::to_value(current_at(&f.db, f.now)?.context("accepted feedback")?)?;
        assert_eq!(retained["opening"]["phase"], "correction");
        assert_eq!(f.command(miss)?.reply, accepted.reply);
        assert_eq!(f.db.total_changes(), writes);
        let step = json!({"dataset":"opening-test","run":retained["opening"]["run"],
                          "revision":retained["opening"]["revision"]});
        let pending = json!({"step":step,"request":"c".repeat(32),"expected":0,
                            "note":{"text":"Wait","shapes":[]}});
        let read = |db: &mut Connection| mistake(db, serde_json::from_value(step.clone())?);
        let eligible = !matches!(change, "withdraw_step" | "accept_move")
            && !(change == "withdraw_target" && target_miss);
        assert_eq!(read(&mut f.db)?.is_null(), !eligible, "{change} target={target_miss}");
        let result = save_mistake(&mut f.db, serde_json::from_value(pending)?)?;
        if eligible {
            assert_eq!(result["revision"], 1);
            assert_eq!(read(&mut f.db)?["note"]["text"], "Wait");
        } else {
            assert_eq!(result["status"], "unavailable");
            assert_eq!(f.db.total_changes(), writes);
        }
        let writes = f.db.total_changes();
        f.db.flush_prepared_statement_cache();
        f.db.authorizer(Some(|event: AuthContext<'_>| match event.action {
            AuthAction::Read { table_name, .. }
                if !matches!(
                    table_name,
                    "metadata"
                        | "opening_session_receipt"
                        | "opening_command_archive"
                        | "opening_session_current"
                        | "opening_session_run"
                ) =>
            {
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }));
        for kind in ["advance", "replay", "reveal", "leave"] {
            let error = f.send(&retained, json!({"kind": kind})).unwrap_err();
            assert!(matches!(
                error.downcast_ref::<Conflict>(),
                Some(Conflict::Attempt)
            ));
        }
        f.db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        assert_eq!(f.db.total_changes(), writes);
        let terminal = f.play(&retained, correction)?;
        assert_eq!(terminal["opening"]["phase"], "complete");
        assert_eq!(terminal["opening"]["index"], index);
        assert_eq!(terminal["opening"]["feedback"]["moves"], moves);
        assert_eq!(
            terminal["opening"]["assessment"],
            retained["opening"]["assessment"]
        );
        let leave = f.command(f.input(&terminal, json!({"kind":"leave"})))?;
        assert!(leave.reply["view"].is_null());
        assert_eq!(f.assessments()?, 1);
    }
    Ok(())
}

#[test]
fn passive_current_cannot_resume_yesterdays_deep_prompt_as_todays_recall() -> Result<()> {
    let mut f = Fixture::new()?;
    let cards = f.route(&GP)?;
    let first = f.start(&cards[3])?;
    let prompt = f.prefix(first, false)?;
    assert_eq!(prompt["opening"]["role"], "scheduled");
    let schedules = f.schedules()?;
    let writes = f.db.total_changes();
    f.now += 86_400;

    let expired = serde_json::to_value(current_at(&f.db, f.now)?.unwrap())?;
    assert_eq!(expired["opening"]["phase"], "changed");
    assert_eq!(
        expired["opening"]["revision"],
        prompt["opening"]["revision"]
    );
    assert_eq!(expired["legal"], json!([]));
    assert!(expired["opening"]["role"].is_null());
    assert!(expired["opening"]["feedback"].is_null());
    assert!(expired["opening"]["assessment"].is_null());
    assert_eq!(f.db.total_changes(), writes, "Current is read-only");
    assert_eq!(f.assessments()?, 0);

    let leave = f.command(f.input(&expired, json!({"kind":"leave"})))?;
    assert_eq!(leave.finished, Some((f.work, false)));
    assert!(leave.reply["view"].is_null());
    let restarted = f.start(&cards[3])?;
    assert_eq!(restarted["opening"]["index"], 0);
    assert_eq!(restarted["opening"]["role"], "recall");
    assert_eq!(f.schedules()?, schedules);
    Ok(())
}

#[test]
fn expired_untouched_black_exercise_omits_its_initial_opponent_animation() -> Result<()> {
    let mut f = Fixture::new()?;
    let mut board = chess::position("")?;
    let route = chess::Route {
        fen: chess::fen(&board),
        moves: vec!["e2e4".into()],
    };
    board.play_unchecked(chess::parse_move(&board, "e2e4")?);
    f.db.execute(
        "INSERT INTO cards(id,kind,title,color,fen,position_id,repertoire_id,answer_version,answers,context)
         VALUES('black-target','opening','Black','black',?1,?2,'black','v1','[\"e7e5\"]',?3)",
        (chess::fen(&board),chess::position_id(&board),serde_json::to_string(&route)?),
    )?;
    let first = f.start("black-target")?;
    assert_eq!(first["opening"]["revision"], 0);
    assert_eq!(first["opening"]["arrival"]["moves"], json!(["e2e4"]));
    assert_eq!(first["opening"]["last_move"], "e2e4");
    let writes = f.db.total_changes();
    let resumed = serde_json::to_value(current_at(&f.db, f.now)?.unwrap())?;
    assert_eq!(resumed["opening"]["last_move"], "e2e4");
    assert!(resumed["opening"].get("arrival").is_none());
    assert_eq!(f.db.total_changes(), writes);
    // A predecessor exercise without arrival metadata stays resumable.
    f.db.execute("UPDATE opening_session_run SET exercise=json_remove(exercise,'$.initial_opponent_move')", [])?;
    let legacy = serde_json::to_value(current_at(&f.db, f.now)?.unwrap())?;
    assert!(legacy["opening"].get("last_move").is_none());
    assert_eq!(legacy["fen"], first["fen"]);
    assert_eq!(legacy["legal"], first["legal"]);
    f.now += 86_400;
    let writes = f.db.total_changes();
    let expired = serde_json::to_value(current_at(&f.db, f.now)?.unwrap())?;
    assert_eq!(expired["opening"]["phase"], "changed");
    assert_eq!(expired["opening"]["revision"], 0);
    assert!(expired["opening"].get("arrival").is_none());
    assert!(expired["opening"].get("guide").is_none());
    assert_eq!(expired["legal"], json!([]));
    assert_eq!(f.db.total_changes(), writes);
    let leave = f.command(f.input(&expired, json!({"kind":"leave"})))?;
    assert_eq!(leave.finished, Some((f.work, false)));
    assert!(leave.reply["view"].is_null());
    Ok(())
}

#[test]
fn unknown_prefix_is_shown_without_an_assessment_or_recall_coverage() -> Result<()> {
    let mut f = Fixture::new()?;
    let cards = f.route(&GP)?;
    f.db.execute("DELETE FROM learning WHERE card_id=?1", [&cards[0]])?;
    let first = f.start(&cards[3])?;
    assert_eq!(first["opening"]["role"], "show");
    assert_eq!(first["opening"]["guide"], "e2e4");
    assert_eq!(first["legal"], json!([]));
    let shown = f.send(&first, json!({"kind":"replay"}))?;
    assert_eq!(
        shown["opening"]["feedback"]["moves"],
        json!(["e2e4", "e7e5"])
    );
    assert_eq!(f.count("opening_session_coverage")?, 0);
    assert_eq!(f.assessments()?, 0);
    assert_eq!(f.count("learning")?, 3);
    let next = f.advance(&shown)?;
    assert_eq!(next["opening"]["role"], "recall");
    assert_eq!(next["opening"]["last_move"], "e7e5");
    let writes = f.db.total_changes();
    let resumed = serde_json::to_value(current_at(&f.db, f.now)?.unwrap())?;
    assert_eq!(resumed["opening"]["last_move"], "e7e5");
    assert_eq!(resumed["fen"], next["fen"]);
    assert_eq!(f.db.total_changes(), writes);
    let correction = f.send(&next, json!({"kind":"reveal"}))?;
    assert_eq!(correction["opening"]["phase"], "correction");
    assert_eq!(correction["opening"]["last_move"], "e7e5");
    Ok(())
}

#[test]
fn a_context_miss_is_again_once_and_correction_is_ungraded() -> Result<()> {
    let mut f = Fixture::new()?;
    let cards = f.route(&GP)?;
    let view = f.start(&cards[3])?;
    let command = f.input(&view, json!({"kind":"play","movement":"d2d4"}));
    let accepted = f.command(command.clone())?;
    assert!(
        accepted.finished.is_none(),
        "incidental error cannot finish selected target"
    );
    let correction = accepted.reply["view"].clone();
    assert_eq!(correction["opening"]["phase"], "correction");
    assert_eq!(correction["opening"]["guide"], "e2e4");
    assert_eq!(correction["opening"]["feedback"]["rating"], "Again");
    assert_eq!(correction["opening"]["feedback"]["moves"], json!([]));
    assert_eq!(f.assessments()?, 1);
    let writes = f.db.total_changes();
    let replayed = f.command(command)?;
    assert_eq!(replayed.reply, accepted.reply);
    assert!(replayed.finished.is_none());
    assert_eq!(writes, f.db.total_changes());
    let corrected = f.play(&correction, "e2e4")?;
    assert_eq!(corrected["opening"]["phase"], "complete");
    assert_eq!(
        corrected["opening"]["feedback"]["moves"],
        json!(["e2e4", "e7e5"])
    );
    assert_eq!(f.assessments()?, 1);
    let leave = f.command(f.input(&corrected, json!({"kind":"leave"})))?;
    assert_eq!(leave.finished, Some((1, false)));
    assert!(leave.reply["view"].is_null());
    assert_eq!(
        f.db.query_row(
            "SELECT count(*) FROM attempts WHERE card_id=?1 AND result IS NOT NULL",
            [&cards[3]],
            |r| r.get::<_, i64>(0)
        )?,
        0
    );
    Ok(())
}

#[test]
fn selected_new_target_is_taught_only_when_context_reaches_it() -> Result<()> {
    let mut f = Fixture::new()?;
    let cards = f.route(&GP)?;
    f.db.execute("DELETE FROM learning WHERE card_id=?1", [&cards[3]])?;
    let first = f.start(&cards[3])?;
    assert_eq!(f.count("learning")?, 3);
    assert_eq!(f.count("opening_session_coverage")?, 0);
    let target = f.prefix(first, false)?;
    assert_eq!(target["opening"]["role"], "teach");
    assert_eq!(target["opening"]["guide"], "c2c3");
    assert_eq!(f.count("learning")?, 3);
    let complete = f.play(&target, "c2c3")?;
    assert_eq!(complete["opening"]["phase"], "complete");
    assert_eq!(f.count("learning")?, 4);
    assert_eq!(f.assessments()?, 1);
    Ok(())
}

#[test]
fn prefix_content_version_change_ends_run_without_grading_and_releases_ticket() -> Result<()> {
    let mut f = Fixture::new()?;
    let cards = f.route(&GP)?;
    let first = f.start(&cards[3])?;
    f.db.execute(
        "UPDATE cards SET answer_version='changed' WHERE id=?1",
        [&cards[0]],
    )?;
    let result = f.command(f.input(&first, json!({"kind":"play","movement":"e2e4"})))?;
    assert_eq!(result.reply["view"]["opening"]["phase"], "changed");
    assert_eq!(result.finished, Some((1, false)));
    assert_eq!(f.assessments()?, 0);
    assert_eq!(f.count("opening_session_coverage")?, 0);
    Ok(())
}

#[test]
fn invalidated_advance_replays_changed_prefix_after_accepted_playback() -> Result<()> {
    for (expired, deeper) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut f = Fixture::new()?;
        let cards = f.route(&GP)?;
        let first = f.start(&cards[3])?;
        let (prompt, movement, reply, next_card, revision, prior) = if deeper {
            let prefix = f.play(&first, "e2e4")?;
            (f.advance(&prefix)?, "g1f3", "b8c6", 2, 4, Some("e7e5"))
        } else {
            (first, "e2e4", "e7e5", 1, 2, None)
        };
        let accepted = f.play(&prompt, movement)?;
        assert_eq!(
            accepted["opening"]["feedback"]["moves"],
            json!([movement, reply])
        );
        assert_ne!(accepted["fen"], prompt["fen"]);

        let schedules = f.schedules()?;
        let coverage = f.count("opening_session_coverage")?;
        let command = f.input(&accepted, json!({"kind":"advance"}));
        if expired {
            f.now += 86_400;
        } else {
            f.db.execute(
                "UPDATE cards SET answer_version='changed' WHERE id=?1",
                [&cards[next_card]],
            )?;
        }
        let changed = f.command(command.clone())?;
        let view = &changed.reply["view"];
        assert_eq!(changed.finished, Some((1, false)));
        assert_eq!(view["opening"]["phase"], "changed");
        assert_eq!(view["opening"]["index"], accepted["opening"]["index"]);
        assert_eq!(view["opening"]["revision"], revision);
        assert_eq!(view["fen"], prompt["fen"]);
        assert_eq!(view["opening"].get("last_move").and_then(Value::as_str), prior);
        assert!(view["opening"]["feedback"].is_null());
        assert!(view["opening"]["assessment"].is_null());
        assert_eq!(view["legal"], json!([]));
        assert_eq!(f.assessments()?, 0);
        assert_eq!(f.schedules()?, schedules);
        assert_eq!(f.count("opening_session_coverage")?, coverage);

        let writes = f.db.total_changes();
        let replay = f.command(command)?;
        assert_eq!(replay.reply, changed.reply);
        assert_eq!(replay.finished, None);
        assert_eq!(f.db.total_changes(), writes);
    }
    Ok(())
}

#[test]
fn exact_content_version_is_part_of_daily_coverage() -> Result<()> {
    let mut f = Fixture::new()?;
    let cards = f.route(&GP)?;
    let first = f.start(&cards[3])?;
    let accepted = f.play(&first, "e2e4")?;
    f.send(&accepted, json!({"kind":"leave"}))?;
    f.db.execute(
        "UPDATE cards SET answer_version='new-authored-answer' WHERE id=?1",
        [&cards[0]],
    )?;
    let again = f.start(&cards[3])?;
    assert_eq!(again["opening"]["role"], "recall");
    Ok(())
}

#[test]
fn transposed_paths_share_the_exact_position_and_reply_not_a_path_prefix() -> Result<()> {
    let mut f = Fixture::new()?;
    let a = f.route(&[
        "g1f3", "d7d5", "g2g3", "g8f6", "f1g2", "g7g6", "e1g1", "f8g7", "d2d3",
    ])?;
    let b = f.route(&[
        "g2g3", "d7d5", "g1f3", "g8f6", "f1g2", "b7b6", "e1g1", "c8b7", "d2d3",
    ])?;
    assert_eq!(a[2], b[2], "the paths reach the same chess position");
    f.db.execute(
        "UPDATE cards SET answers='[\"g1f3\",\"g2g3\"]',answer_version='both-root-replies' WHERE id=?1",
        [&a[0]],
    )?;
    let mut view = f.start(&a[4])?;
    for movement in ["g1f3", "g2g3", "f1g2", "e1g1"] {
        assert_eq!(view["opening"]["role"], "recall");
        let accepted = f.play(&view, movement)?;
        view = f.advance(&accepted)?;
    }
    let complete = f.play(&view, "d2d3")?;
    f.send(&complete, json!({"kind":"leave"}))?;
    let mut view = f.start(&b[4])?;
    for movement in ["g2g3", "g1f3"] {
        assert_eq!(view["opening"]["role"], "recall");
        let accepted = f.play(&view, movement)?;
        view = f.advance(&accepted)?;
    }
    assert_eq!(view["opening"]["index"], 2);
    assert_eq!(view["opening"]["role"], "replay");
    let replayed = f.send(&view, json!({"kind":"replay"}))?;
    assert_eq!(
        replayed["opening"]["feedback"]["moves"],
        json!(["f1g2", "b7b6"])
    );
    Ok(())
}

#[test]
fn an_authored_alternate_is_correct_and_restores_the_route_without_an_again() -> Result<()> {
    let mut f = Fixture::new()?;
    let cards = f.route(&GP)?;
    f.db.execute(
        "UPDATE cards SET answers='[\"e2e4\",\"d2d4\"]',answer_version='two-replies' WHERE id=?1",
        [&cards[0]],
    )?;
    let before = f.schedules()?;
    let first = f.start(&cards[3])?;
    let restore = f.play(&first, "d2d4")?;
    assert_eq!(restore["opening"]["phase"], "correction");
    assert_eq!(restore["opening"]["feedback"]["correct"], true);
    assert!(restore["opening"]["feedback"]["rating"].is_null());
    assert_eq!(restore["opening"]["guide"], "e2e4");
    assert_eq!(f.assessments()?, 0);
    assert_eq!(f.count("opening_session_coverage")?, 1);
    let continued = f.play(&restore, "e2e4")?;
    assert_eq!(continued["opening"]["phase"], "accepted");
    assert_eq!(f.count("opening_session_coverage")?, 2);
    assert_eq!(f.schedules()?, before);
    Ok(())
}

#[test]
fn accepted_legacy_commands_replay_without_a_runtime_interpreter() -> Result<()> {
    let mut f = Fixture::new()?;
    let reply = json!({"dataset":"opening-test","run":200,"revision":5,
        "action":{"kind":"repeat"},"view":{"old":"immutable receipt"}});
    f.db.execute(
        "INSERT INTO opening_command_archive VALUES(200,5,?1,?2)",
        (r#"{"kind":"repeat"}"#, serde_json::to_string(&reply)?),
    )?;
    let writes = f.db.total_changes();
    let result = f.command(
        json!({"dataset":"opening-test","run":200,"revision":5,"action":{"kind":"repeat"}}),
    )?;
    assert_eq!(result.reply, reply);
    assert!(result.finished.is_none());
    assert_eq!(f.db.total_changes(), writes);
    let unaccepted = f.command(
        json!({"dataset":"opening-test","run":200,"revision":6,"action":{"kind":"repeat"}}),
    );
    assert!(
        unaccepted.err().is_some_and(|error| matches!(
            error.downcast_ref::<Conflict>(),
            Some(Conflict::Attempt)
        ))
    );
    assert_eq!(f.db.total_changes(), writes);
    Ok(())
}

#[test]
fn missing_or_wrong_context_never_issues_a_direct_position_fallback() -> Result<()> {
    for bad in [None, Some("{}"), Some(r#"{"fen":"","moves":[]}"#)] {
        let mut f = Fixture::new()?;
        let cards = f.route(&GP)?;
        f.db.execute("UPDATE cards SET context=?2 WHERE id=?1", (&cards[3], bad))?;
        let writes = f.db.total_changes();
        let error = f
            .start(&cards[3])
            .err()
            .expect("invalid context must not issue");
        assert!(error.is::<ContextUnavailable>());
        assert_eq!(f.db.total_changes(), writes);
        assert!(!has_current(&f.db)?);
        assert_eq!(f.count("attempts")?, 0);
    }
    Ok(())
}

#[test]
fn singleton_context_caps_authoritative_payload_on_issue_and_resume() -> Result<()> {
    use crate::study::Next;

    for oversized in [false, true] {
        let mut f = Fixture::new()?;
        let cards = f.route(&GP)?;
        let card = &cards[3];
        let valid: String =
            f.db.query_row("SELECT context FROM cards WHERE id=?1", [card], |r| {
                r.get(0)
            })?;
        let invalid = if oversized {
            " ".repeat(MAX_CONTEXT_BYTES) + &valid
        } else {
            "{ invalid JSON".to_owned()
        };
        f.db.execute(
            "UPDATE cards SET published_context=?2 WHERE id=?1",
            (card, &invalid),
        )?;
        let writes = f.db.total_changes();
        assert!(matches!(f.start(card), Err(error) if error.is::<ContextUnavailable>()));
        assert_eq!(f.db.total_changes(), writes);
        assert!(!has_current(&f.db)?);
        assert_eq!(f.count("attempts")?, 0);

        f.db.execute(
            "UPDATE cards SET context=?2,published_context=?3 WHERE id=?1",
            (card, &invalid, &valid),
        )?;
        let issued = f.start(card)?;
        let resumed = |f: &mut Fixture| -> Result<Value> {
            let now = f.now;
            let next = crate::review::next_at(
                &mut f.db,
                Next {
                    after: None,
                    dataset: None,
                },
                now,
            )?;
            Ok(serde_json::to_value(next.unwrap())?)
        };
        assert_eq!(resumed(&mut f)?, issued);
        let play = f.input(&issued, json!({"kind":"play","movement":"e2e4"}));
        let accepted = f.command(play.clone())?.reply;
        assert_eq!(accepted["view"]["opening"]["phase"], "accepted");

        f.db.execute(
            "UPDATE cards SET context=?2,published_context=?3 WHERE id=?1",
            (card, &valid, &invalid),
        )?;
        let writes = f.db.total_changes();
        assert_eq!(resumed(&mut f)?["opening"]["phase"], "changed");
        assert_eq!(f.command(play)?.reply, accepted);
        assert_eq!(f.db.total_changes(), writes);
        let advance = f.input(&accepted["view"], json!({"kind":"advance"}));
        let applied = f.command(advance.clone())?;
        assert_eq!(applied.reply["view"]["opening"]["phase"], "changed");
        assert_eq!(applied.finished, Some((f.work, false)));
        assert_eq!(f.assessments()?, 0);
        let writes = f.db.total_changes();
        assert_eq!(f.command(advance)?.reply, applied.reply);
        assert_eq!(f.db.total_changes(), writes);
    }
    Ok(())
}

#[test]
fn predecessor_prompt_pins_context_incarnation_after_receipt_replay() -> Result<()> {
    let mut f = Fixture::new()?;
    let cards = f.route(&GP)?;
    let issued = f.start(&cards[3])?;
    let run = issued["opening"]["run"].as_i64().unwrap();
    f.db.execute(
        "UPDATE opening_session_run SET exercise=json_remove(exercise,
            '$.content[0].epoch','$.content[1].epoch','$.content[2].epoch','$.content[3].epoch')
         WHERE id=?1",
        [run],
    )?;
    assert_eq!(
        serde_json::to_value(current_at(&f.db, f.now)?.unwrap())?,
        issued
    );
    let play = f.input(&issued, json!({"kind":"play","movement":"e2e4"}));
    let accepted = f.command(play.clone())?.reply;
    assert_eq!(accepted["view"]["opening"]["phase"], "accepted");

    f.db.execute(
        "UPDATE cards SET epoch=17 WHERE id IN (?1,?2)",
        (&cards[0], &cards[1]),
    )?;
    let writes = f.db.total_changes();
    assert_eq!(f.command(play)?.reply, accepted);
    assert_eq!(f.db.total_changes(), writes);
    let next = f.advance(&accepted["view"])?;
    assert_eq!(next["opening"]["phase"], "changed");
    assert_eq!(f.assessments()?, 0);
    Ok(())
}

#[test]
fn accepted_assessment_replays_after_catalog_incarnation_changes() -> Result<()> {
    let mut f = Fixture::new()?;
    let cards = f.route(&["e2e4"])?;
    let issued = f.start(&cards[0])?;
    let play = f.input(&issued, json!({"kind":"play","movement":"e2e4"}));
    let accepted = f.command(play.clone())?.reply;
    assert_eq!(accepted["view"]["opening"]["feedback"]["rating"], "Good");
    assert_eq!(f.assessments()?, 1);
    f.db.execute("UPDATE cards SET epoch=17 WHERE id=?1", [&cards[0]])?;
    let writes = f.db.total_changes();
    assert_eq!(f.command(play)?.reply, accepted);
    assert_eq!(f.db.total_changes(), writes);
    assert_eq!(f.assessments()?, 1);
    Ok(())
}

#[test]
fn adapter_commands_are_independent_of_selection_and_generation_storage() -> Result<()> {
    let mut f = Fixture::new()?;
    let cards = f.route(&GP)?;
    f.db.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::Read { table_name, .. }
            if table_name.starts_with("daily_")
                || table_name.starts_with("prepared_")
                || table_name.starts_with("queue_")
                || table_name.starts_with("repeat_")
                || table_name == "deck"
                || table_name == "openings" =>
        {
            Authorization::Deny
        }
        _ => Authorization::Allow,
    }));
    let first = f.start(&cards[3])?;
    let target = f.prefix(first, false)?;
    let complete = f.play(&target, "c2c3")?;
    assert_eq!(complete["opening"]["phase"], "complete");
    let command = f.input(&complete, json!({"kind":"leave"}));
    let _ = f.command(command.clone())?;
    let writes = f.db.total_changes();
    let _ = f.command(command)?;
    assert_eq!(writes, f.db.total_changes());
    Ok(())
}

#[test]
fn opening_adapter_stages_assessment_without_writing_learning_or_queue() -> Result<()> {
    use AuthAction::{Delete, Insert, Read, Select, Update};

    let mut fixture = Fixture::new()?;
    let cards = fixture.route(&["e2e4"])?;
    let issued = fixture.start(&cards[0])?;
    let input = fixture.input(&issued, json!({"kind":"play","movement":"e2e4"}));
    let before = fixture.schedules()?;
    let tx = fixture.db.transaction_with_behavior(Immediate)?;
    tx.flush_prepared_statement_cache();
    tx.authorizer(Some(|event: AuthContext<'_>| {
        let allowed = match event.action {
            Read { table_name, .. } => matches!(
                table_name,
                "metadata"
                    | "cards"
                    | "active_cards"
                    | "active_opening_position"
                    | "opening_catalog_head"
                    | "opening_catalog_reply"
                    | "current_opening_catalog_reply"
                    | "learning"
                    | "attempts"
                    | "opening_session_current"
                    | "opening_session_run"
                    | "opening_session_receipt"
                    | "opening_command_archive"
                    | "opening_session_coverage"
            ),
            Insert {
                table_name: "opening_session_coverage",
            }
            | AuthAction::Function {
                function_name: "coalesce" | "octet_length" | "length",
            }
            | Select => true,
            _ => false,
        };
        if allowed {
            Authorization::Allow
        } else {
            eprintln!("Unexpected staged Study SQL capability: {event:?}");
            Authorization::Deny
        }
    }));
    let staged = apply(&tx, serde_json::from_value(input)?, fixture.now, None);
    tx.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    let Transition::Pending(pending) = staged? else {
        panic!("expected an unaccepted transition");
    };
    let assessment = pending.assessment.as_ref().expect("target assessment");
    assert_eq!(assessment.card, cards[0]);
    assert_eq!(assessment.work, Some(fixture.work));
    assert!(matches!(assessment.rating, Rating::Good));
    tx.flush_prepared_statement_cache();
    let repeat = assess(&tx, assessment, fixture.now)?;
    tx.authorizer(Some(|event: AuthContext<'_>| match event.action {
        Insert {
            table_name: "opening_session_receipt",
        }
        | Update {
            table_name: "attempts" | "opening_session_run",
            ..
        } => Authorization::Allow,
        Insert { .. } | Update { .. } | Delete { .. } => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    let applied = finalize(&tx, pending, Some(repeat))?;
    assert_eq!(applied.finished, Some((fixture.work, true)));
    assert_eq!(
        applied.reply["view"]["opening"]["feedback"]["rating"],
        "Good"
    );
    tx.commit()?;
    fixture
        .db
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    assert_ne!(fixture.schedules()?, before);
    assert_eq!(fixture.assessments()?, 1);
    Ok(())
}

#[test]
fn departure_disclosure_requires_the_current_revealed_revision() -> Result<()> {
    let mut f = Fixture::new()?;
    f.now = chrono::Utc::now().timestamp();
    let cards = f.route(&GP)?;
    let blind = f.start(&cards[3])?;
    let query = |view: &Value| StepQuery {
        dataset: "opening-test".into(),
        run: view["opening"]["run"].as_i64().unwrap(),
        revision: view["opening"]["revision"].as_i64().unwrap(),
    };
    assert!(disclosed_step(&f.db, query(&blind))?.is_none());
    let revealed = f.send(&blind, json!({"kind":"reveal"}))?;
    assert!(disclosed_step(&f.db, query(&blind))?.is_none());
    assert_eq!(
        disclosed_step(&f.db, query(&revealed))?.unwrap().0,
        cards[0]
    );
    let accepted = f.play(&revealed, "e2e4")?;
    assert_eq!(accepted["opening"]["phase"], "complete");
    f.send(&accepted, json!({"kind":"leave"}))?;
    let next = f.start(&cards[3])?;
    assert!(disclosed_step(&f.db, query(&accepted))?.is_none());
    assert!(disclosed_step(&f.db, query(&next))?.is_none());
    Ok(())
}

#[test]
fn addressed_repertoire_label_and_answer_are_independent_at_the_same_position() -> Result<()> {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let mut f = Fixture::new()?;
    let mut board = chess::position("")?;
    let context = serde_json::to_string(&chess::Route {
        fen: chess::fen(&board),
        moves: vec!["e2e4".into()],
    })?;
    board.play_unchecked(chess::parse_move(&board, "e2e4")?);
    let fen = chess::fen(&board);
    let position = chess::position_id(&board);
    for (id, label, movement) in [("caro", "Caro-Kann", "c7c6"), ("e45", "E45", "e7e6")] {
        f.db.execute(
            "INSERT INTO repertoire_choices(repertoire_id,color,example_line) VALUES(?1,'black',?2), (?1,'white','Wrong color')",
            (id, label),
        )?;
        f.db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,repertoire_id,answer_version,answers,context,study_label)
             VALUES(?1,'opening','Authored line title','black',?2,?3,?1,'v1',?4,?5,?6)",
            (id, &fen, &position, serde_json::to_string(&[movement])?, &context, label),
        )?;
        f.db.execute(
            "INSERT INTO learning VALUES(?1,3,5,?2,?3)",
            (id, f.now - 172_800, f.now - 86_400),
        )?;
        let forbidden_reads = Arc::new(AtomicUsize::new(0));
        let observed = forbidden_reads.clone();
        f.db.flush_prepared_statement_cache();
        f.db.authorizer(Some(move |event: AuthContext<'_>| match event.action {
            AuthAction::Read {
                table_name: "repertoire_choices",
                ..
            } => {
                observed.fetch_add(1, Ordering::Relaxed);
                Authorization::Deny
            }
            AuthAction::Read {
                table_name: "current_opening_catalog_reply",
                column_name: "study_label",
            } => {
                observed.fetch_add(1, Ordering::Relaxed);
                Authorization::Deny
            }
            AuthAction::Read {
                table_name: "opening_session_run",
                column_name: "issued_repertoire_label",
            } => {
                observed.fetch_add(1, Ordering::Relaxed);
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }));
        let issued = f.start(id)?;
        assert_eq!(issued["opening"]["arrival"]["moves"], json!(["e2e4"]));
        assert!(issued["opening"].get("repertoire_label").is_none());
        let run = issued["opening"]["run"].as_i64().unwrap();
        let exercise: String = f.db.query_row(
            "SELECT exercise FROM opening_session_run WHERE id=?1",
            [run],
            |row| row.get(0),
        )?;
        assert!(!exercise.contains(label));
        // Retained run JSON from the former writer can still contain arrival.
        f.db.execute(
            "UPDATE opening_session_run SET exercise=json_set(exercise,'$.arrival',json(?2))
             WHERE id=?1",
            (
                issued["opening"]["run"].as_i64().unwrap(),
                issued["opening"]["arrival"].to_string(),
            ),
        )?;
        let mut settled = issued.clone();
        settled["opening"]
            .as_object_mut()
            .unwrap()
            .remove("arrival");
        let writes = f.db.total_changes();
        let dataset = db::dataset(&f.db)?;
        assert_eq!(
            serde_json::to_value(current_at(&f.db, f.now)?.unwrap())?,
            settled
        );
        assert_eq!(
            serde_json::to_value(
                crate::review::next_at(
                    &mut f.db,
                    crate::study::Next {
                        dataset: Some(dataset),
                        after: None,
                    },
                    f.now,
                )?
                .unwrap()
            )?,
            settled
        );
        assert_eq!(f.db.total_changes(), writes);
        let command = f.input(&issued, json!({"kind":"play","movement":movement}));
        let accepted = f.command(command.clone())?.reply;
        assert_eq!(accepted["view"]["opening"]["feedback"]["rating"], "Good");
        assert!(
            accepted["view"]["opening"]
                .get("repertoire_label")
                .is_none()
        );
        let receipt = |db: &Connection| -> Result<String> {
            Ok(db.query_row(
                "SELECT reply FROM opening_session_receipt WHERE run=?1 AND revision=0",
                [run],
                |row| row.get(0),
            )?)
        };
        let accepted_bytes = receipt(&f.db)?;

        let writes = f.db.total_changes();
        assert_eq!(f.command(command)?.reply, accepted);
        assert_eq!(f.db.total_changes(), writes);
        assert_eq!(forbidden_reads.load(Ordering::Relaxed), 0);
        f.db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        let query = RunQuery {
            dataset: db::dataset(&f.db)?,
            run: issued["opening"]["run"].as_i64().unwrap(),
        };
        let (repertoire, color) = label_address(&f.db, query)?.unwrap();
        assert_eq!(
            catalog::repertoire_label(&f.db, &repertoire, &color)?.as_deref(),
            Some(label)
        );
        for name in ["Renamed", label] {
            f.db.execute("UPDATE repertoire_choices SET example_line=?1 WHERE repertoire_id=?2 AND color=?3",
                         (name, &repertoire, &color))?;
            assert_eq!(catalog::repertoire_label(&f.db, &repertoire, &color)?.as_deref(), Some(name));
            assert_eq!(serde_json::to_value(current_at(&f.db, f.now)?.unwrap())?, accepted["view"]);
            assert_eq!(receipt(&f.db)?, accepted_bytes);
        }
        f.send(&accepted["view"], json!({"kind":"leave"}))?;
    }
    assert_eq!(f.assessments()?, 2);
    Ok(())
}

#[test]
fn prepared_opening_and_receipt_do_not_depend_on_card_titles() -> Result<()> {
    use crate::{daily_store, queue_store, review};

    for (title, movement, expected) in [
        ("🧩".repeat(MAX_EXERCISE_BYTES / 4), "e2e4", "Good"),
        (String::new(), "e2e4", "Good"),
        ("Changed title".into(), "d2d4", "Again"),
    ] {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("opening-display.sqlite3");
        let mut db = db::Database::init(&database)?;
        let now = chrono::Utc::now().timestamp();
        catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Repertoire heading".into(),
                color: "white".into(),
                start_at: 0,
                route: chess::Route {
                    fen: String::new(),
                    moves: vec!["e2e4".into()],
                },
            },
            None,
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, now)?;
        db.execute("UPDATE cards SET title=?1 WHERE kind='opening'", [&title])?;

        // The broad compatibility views appear in some Queue statements.
        // Deny a consumer's title projection, including any new direct read.
        let deny_title = |event: AuthContext<'_>| match event.action {
            AuthAction::Read {
                column_name: "title",
                ..
            } if event.accessor.is_none() => Authorization::Deny,
            _ => Authorization::Allow,
        };
        if title.len() < MAX_EXERCISE_BYTES {
            db.flush_prepared_statement_cache();
            db.authorizer(Some(deny_title));
        }
        let dataset = db::dataset(&db)?;
        let next = || study::Next {
            dataset: Some(dataset.clone()),
            after: None,
        };
        let issued = serde_json::to_value(review::next_at(&mut db, next(), now)?.unwrap())?;
        assert!(issued["opening"].get("repertoire_label").is_none());
        assert_eq!(issued["opening"]["role"], "teach");
        assert_eq!(issued["title"], "");
        let run = issued["opening"]["run"].as_i64().unwrap();
        let exercise: String = db.query_row(
            "SELECT exercise FROM opening_session_run WHERE id=?1",
            [run],
            |row| row.get(0),
        )?;
        assert!(
            serde_json::from_str::<Value>(&exercise)?
                .get("title")
                .is_none()
        );
        // A retained run may still carry the old field.
        db.execute(
            "UPDATE opening_session_run SET exercise=json_set(exercise,'$.title','legacy title') WHERE id=?1",
            [run],
        )?;
        let resumed = serde_json::to_value(review::next_at(&mut db, next(), now)?.unwrap())?;
        assert_eq!(resumed, issued);

        let command = || Command {
            dataset: dataset.clone(),
            run,
            revision: 0,
            action: json!({"kind":"play","movement":movement}),
        };
        let accepted = review::opening_command_at(&mut db, command(), now)?;
        assert_eq!(accepted["view"]["opening"]["feedback"]["rating"], expected);
        assert_eq!(
            db.query_row("SELECT count(*) FROM learning", [], |row| row
                .get::<_, i64>(0))?,
            1
        );
        drop(db);
        let mut reopened = db::Database::open(&database)?;
        reopened.authorizer(Some(deny_title));
        let writes = reopened.total_changes();
        assert_eq!(
            review::opening_command_at(&mut reopened, command(), now)?,
            accepted
        );
        assert_eq!(reopened.total_changes(), writes);
    }
    Ok(())
}

#[test]
fn malformed_projected_labels_leave_opening_issuance_and_recovery_available() -> Result<()> {
    let mut f = Fixture::new()?;
    let cards = f.route(&["e2e4"])?;
    for label in [
        "NULL",
        "'   '",
        "x'41'",
        "CAST(x'FF' AS TEXT)",
        "hex(zeroblob(2049))",
    ] {
        f.db.execute(
            &format!("UPDATE cards SET study_label={label} WHERE id=?1"),
            [&cards[0]],
        )?;
        let issued = f.start(&cards[0])?;
        assert!(
            issued["opening"].get("repertoire_label").is_none(),
            "{label}"
        );
        let current = serde_json::to_value(current_at(&f.db, f.now)?.unwrap())?;
        assert_eq!(current, issued);
        f.send(&current, json!({"kind":"leave"}))?;
    }
    Ok(())
}

#[test]
fn departure_disclosure_distinguishes_answered_prefix_from_show_and_replay() -> Result<()> {
    let mut f = Fixture::new()?;
    f.now = chrono::Utc::now().timestamp();
    let cards = f.route(&GP)?;
    for (role, action) in [
        ("recall", json!({"kind":"play","movement":"e2e4"})),
        ("replay", json!({"kind":"replay"})),
        ("show", json!({"kind":"replay"})),
    ] {
        if role == "show" {
            f.db.execute("DELETE FROM learning WHERE card_id=?1", [&cards[0]])?;
        }
        let prompt = f.start(&cards[3])?;
        assert_eq!(prompt["opening"]["role"], role);
        let command = f.input(&prompt, action);
        let accepted = f.command(command.clone())?.reply;
        assert_eq!(accepted["view"]["opening"]["phase"], "accepted");
        let restored = serde_json::to_value(current_at(&f.db, f.now)?.unwrap())?;
        assert_eq!(restored, accepted["view"]);
        assert_eq!(
            restored["opening"]["settled_feedback"].as_bool(),
            (role == "recall").then_some(true),
            "{role}"
        );
        assert_eq!(f.command(command.clone())?.reply, accepted);
        let step: StepQuery = serde_json::from_value(json!({
            "dataset":restored["dataset"],"run":restored["opening"]["run"],
            "revision":restored["opening"]["revision"]
        }))?;
        assert_eq!(
            glyph_move(&f.db, step.run, step.revision)?.is_some(),
            role == "recall",
            "{role}"
        );
        // Predecessor receipts lack this disclosure field. Replay the exact
        // serialized view while Current can still recover its action fact.
        let mut predecessor = accepted;
        predecessor["view"]["opening"]
            .as_object_mut()
            .unwrap()
            .remove("settled_feedback");
        f.db.execute(
            "UPDATE opening_session_receipt SET reply=?3 WHERE run=?1 AND revision=?2",
            (step.run, step.revision - 1, predecessor.to_string()),
        )?;
        assert_eq!(f.command(command)?.reply, predecessor);
        let resumed = serde_json::to_value(current_at(&f.db, f.now)?.unwrap())?;
        assert_eq!(resumed, restored);
        assert_eq!(
            disclosed_step(&f.db, step)?.is_some(),
            role == "recall",
            "{role}"
        );
        f.send(&restored, json!({"kind":"leave"}))?;
    }
    Ok(())
}

#[test]
fn opening_pattern_feed_counts_only_accepted_graded_plays() -> Result<()> {
    let mut f = Fixture::new()?;
    let cards = f.route(&TK)?;
    let first = f.start(&cards[0])?;
    let wrong = f.input(&first, json!({"kind":"play","movement":"d2d4"}));
    let accepted = f.command(wrong.clone())?;
    assert_eq!(
        accepted.reply["view"]["opening"]["feedback"]["rating"],
        "Again"
    );
    assert_eq!(f.command(wrong)?.reply, accepted.reply);
    let corrected = f.play(&accepted.reply["view"], "e2e4")?;
    f.send(&corrected, json!({"kind":"leave"}))?;
    let second = f.start(&cards[0])?;
    let revealed = f.send(&second, json!({"kind":"reveal"}))?;
    f.play(&revealed, "e2e4")?;
    let bound = pattern_high_water(&f.db, "italian", "white")?;
    let (cursor, plays) = pattern_page(&f.db, 0, bound, "2000-01-01", "italian", "white")?;
    assert_eq!(cursor, bound);
    assert_eq!(plays.len(), 1);
    assert_eq!(plays[0].1.played, "d2d4");
    assert_eq!(plays[0].1.answers, ["e2e4"]);
    assert!(plays[0].1.wrong);
    assert!(
        pattern_page(&f.db, 0, bound, "2000-01-01", "italian", "black")?
            .1
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn authoring_disclosure_reads_only_addressed_opening_facts() -> Result<()> {
    use crate::study::ActivityAddress;
    use axum::extract::{FromRef, State};

    let fixture = tempfile::tempdir()?;
    let path = fixture.path().join("opening-disclosure.sqlite");
    let mut db = crate::Database::init(&path)?;
    let dataset = db::dataset(&db)?;
    let now = chrono::Utc::now().timestamp();
    let route = chess::Route {
        fen: "".into(),
        moves: GP.map(str::to_owned).to_vec(),
    };
    let repertoire = catalog::save_opening(
        &db,
        &catalog::OpeningInput {
            name: "Italian".into(),
            color: "white".into(),
            route: route.clone(),
            start_at: 0,
        },
        None,
    )?;
    let (line, encoded): (String, String) = db.query_row(
        "SELECT id,route FROM active_opening_routes WHERE repertoire_id=?1",
        [&repertoire],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let position =
        |ply| -> Result<String> { Ok(chess::position_id(&chess::board_at(&route, ply)?)) };
    let card = |ply| -> Result<String> {
        Ok(db.query_row(
            "SELECT id FROM active_opening_position WHERE repertoire_id=?1 AND position_id=?2",
            (&repertoire, position(ply)?),
            |row| row.get(0),
        )?)
    };
    let (prefix, first, last) = (card(0)?, card(4)?, card(6)?);
    db.execute(
        "INSERT INTO learning VALUES(?1,3.0,5.0,?2,?2)",
        (&prefix, now),
    )?;
    let tx = db.transaction_with_behavior(Immediate)?;
    let issued = serde_json::to_value(start_pass(
        &tx,
        &first,
        1,
        now,
        Some(PassContent {
            line,
            version: chess::id(&[&encoded]),
            targets: vec![(4, first.clone()), (6, last)],
            prepared: study_content::prepare_test(&tx, &repertoire, "white", &route)?,
        }),
    )?)?;
    tx.commit()?;
    assert_eq!(issued["opening"]["role"], "recall");
    let id = issued["opening"]["run"].as_i64().unwrap();
    let expected = Some((
        ActivityAddress::Opening {
            run: id,
            revision: 0,
        },
        vec![position(4)?, position(6)?, position(0)?],
    ));
    assert_eq!(
        crate::study_disclosure::blind_positions(&db, now)?,
        expected
    );
    db.execute(
        "UPDATE opening_session_run
         SET exercise=json_set(exercise,'$.repertoire_retries',json('[1]'),
             '$.context_version',json('{}'), '$.content[0].answers',json('false'),
             '$.steps[1].movement',json('{}')),
             state=json_set(state,'$.feedback',json('[1]'), '$.repertoire_nudge',json('{}'))
         WHERE id=?1",
        [id],
    )?;

    db.flush_prepared_statement_cache();
    db.authorizer(Some(|event: AuthContext<'_>| match event.action {
        AuthAction::Select
        | AuthAction::Read {
            table_name: "opening_session_current",
            column_name: "" | "singleton" | "run",
            ..
        }
        | AuthAction::Read {
            table_name: "opening_session_run",
            column_name: "id" | "day" | "state" | "exercise",
            ..
        }
        | AuthAction::Read {
            table_name: "json_each",
            column_name: "key" | "value" | "type",
            ..
        }
        | AuthAction::Function {
            function_name:
                "json_extract" | "json_quote" | "json_type" | "json_array_length" | "octet_length",
        } => Authorization::Allow,
        _ => {
            eprintln!("Opening disclosure attempted an unrelated SQLite capability: {event:?}");
            Authorization::Deny
        }
    }));
    let before = db.total_changes();
    let projected = crate::study_disclosure::blind_positions(&db, now);
    db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    assert_eq!(
        projected?, expected,
        "unrelated retained data cannot gate opening disclosure"
    );
    assert_eq!(db.total_changes(), before);

    let writer = crate::writer::Writer::start(crate::Database::open(&path)?, None)?;
    let app = std::sync::Arc::new(crate::Runtime::new(path, writer, None));
    let browse = async |ply: usize| -> Result<Value> {
        let reply = crate::http_analysis::opening_book(
            State(FromRef::from_ref(&app)),
            axum::http::Request::post("/api/openings/browse")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&json!({
                    "dataset":dataset,"book":{"id":repertoire,"color":"white"},"moves":&GP[..ply],
                }))?))?,
        )
        .await
        .map_err(|error| anyhow::anyhow!("Book ingress rejected: {}", error.status()))?;
        assert!(reply.status().is_success());
        Ok(serde_json::from_slice(
            &axum::body::to_bytes(reply.into_body(), 64 * 1024).await?,
        )?)
    };
    assert_eq!(browse(4).await?["replies_withheld"], true);
    db.execute(
        "UPDATE opening_session_run
         SET state=json_set(state,'$.index',2,'$.revision',7,'$.role','teach') WHERE id=?1",
        [id],
    )?;
    assert_eq!(
        crate::study_disclosure::blind_positions(&db, now)?,
        Some((
            ActivityAddress::Opening {
                run: id,
                revision: 7
            },
            vec![position(6)?]
        ))
    );
    assert_eq!(browse(4).await?["books"][0]["next"], json!(["f1c4"]));
    assert_eq!(browse(6).await?["replies_withheld"], true);

    db.execute("UPDATE opening_session_run SET exercise=json_set(exercise,'$.content[3]',NULL) WHERE id=?1", [id])?;
    assert!(
        crate::study_disclosure::blind_positions(&db, now)
            .unwrap_err()
            .is::<ContextUnavailable>(),
        "a missing future target is unavailable rather than exposed"
    );
    assert_eq!(
        crate::study_disclosure::blind_positions(&db, now + 172_800)?,
        None
    );
    db.execute(
        "UPDATE opening_session_run SET state=json_set(state,'$.index',9999) WHERE id=?1",
        [id],
    )?;
    assert!(
        crate::study_disclosure::blind_positions(&db, now)
            .unwrap_err()
            .is::<ContextUnavailable>()
    );
    db.execute("UPDATE opening_session_run SET state=json_set(state,'$.phase','closed','$.role',json('{}')) WHERE id=?1", [id])?;
    db.flush_prepared_statement_cache();
    db.authorizer(Some(|event: AuthContext<'_>| match event.action {
        AuthAction::Read {
            table_name: "opening_session_run",
            column_name: "exercise",
            ..
        } => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    assert_eq!(
        crate::study_disclosure::blind_positions(&db, now)?,
        None,
        "terminal Study never reads exercise content"
    );
    Ok(())
}

use crate::mistake_notes::{mistake, save_mistake};

#[test]
fn mistake_note_requires_accepted_play() -> Result<()> {
    let mut f = Fixture::new()?;
    f.now = chrono::Utc::now().timestamp();
    f.db.execute_batch(include_str!("../mistake_notes.sql"))?;
    let cards = f.route(&GP)?;
    let prompt = f.start(&cards[3])?;
    let query = |v: &Value| StepQuery { dataset:"opening-test".into(),run:v["opening"]["run"].as_i64().unwrap(),revision:v["opening"]["revision"].as_i64().unwrap() };
    assert!(mistake(&mut f.db,query(&prompt))?.is_null());
    let correction = f.play(&prompt,"d2d4")?;
    let save = || serde_json::from_value(json!({
        "request":"a".repeat(32),"step":query(&correction),"expected":0,
        "note":{"text":"Wait","shapes":[["d4",null]]}
    })).unwrap();
    save_mistake(&mut f.db,save())?;
    save_mistake(&mut f.db,save())?;
    let result = mistake(&mut f.db,query(&correction))?;
    assert_eq!(result["movement"],"d2d4");
    assert_eq!(result["note"]["text"],"Wait");
    assert_eq!(result["revision"],1);
    f.play(&correction,"e2e4")?;
    assert!(mistake(&mut f.db,query(&correction))?.is_null());
    assert_eq!(f.assessments()?,1);
    Ok(())
}

#[test]
fn mistake_replay_never_reauthorizes_or_rewrites_after_advancement() -> Result<()> {

    let mut f = Fixture::new()?;
    f.now = chrono::Utc::now().timestamp();
    f.db.execute_batch(include_str!("../mistake_notes.sql"))?;
    let cards = f.route(&GP)?;
    let prompt = f.start(&cards[3])?;
    let correction = f.play(&prompt, "d2d4")?;
    let input = json!({
        "request": "a".repeat(32),
        "step": {"dataset":"opening-test","run":correction["opening"]["run"],
                 "revision":correction["opening"]["revision"]},
        "expected":0,"note":{"text":"Wait","shapes":[["d4",null]]}
    });
    let save = |db: &mut Connection, command: &Value| {
        save_mistake(db, serde_json::from_value(command.clone())?)
    };
    let before = f.db.total_changes();
    let receipt = save(&mut f.db, &input)?;
    assert_eq!(f.db.total_changes() - before, 2);
    assert_eq!(receipt, json!({"request":input["request"],"revision":1}));
    let mut edit = input.clone();
    edit["request"] = json!("b".repeat(32));
    edit["expected"] = json!(1);
    edit["note"]["text"] = json!("Later");
    save(&mut f.db, &edit)?;
    f.db.flush_prepared_statement_cache();
    f.db.authorizer(Some(|event: AuthContext<'_>| match event.action {
        AuthAction::Read {table_name: "mistake_notes" | "mistake_note_receipts" | "mistake_import_receipts", ..}
        | AuthAction::Insert {table_name: "mistake_notes" | "mistake_note_receipts" | "mistake_import_receipts"}
        | AuthAction::Update {table_name: "mistake_notes", ..}
        | AuthAction::Delete {table_name: "mistake_notes"} => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    f.play(&correction, "e2e4")?;
    assert_eq!(f.assessments()?, 1);
    f.db.flush_prepared_statement_cache();
    f.db.authorizer(Some(|event: AuthContext<'_>| match event.action {
        AuthAction::Read {table_name:"metadata" | "mistake_note_receipts", ..}
        | AuthAction::Select | AuthAction::Transaction { .. } => Authorization::Allow,
        _ => Authorization::Deny,
    }));
    let before = f.db.total_changes();
    assert_eq!(save(&mut f.db, &input)?, receipt);
    edit["request"] = input["request"].clone();
    assert!(save(&mut f.db, &edit).is_err());
    assert_eq!(f.db.total_changes(), before);
    Ok(())
}

#[test]
fn mistake_note_is_hidden_for_blind_prompts_and_changed_publication() -> Result<()> {
    use crate::mistake_notes::browse_mistake;
    let mut f = Fixture::new()?;
    f.now = chrono::Utc::now().timestamp();
    f.db.execute_batch(include_str!("../mistake_notes.sql"))?;
    let cards = f.route(&GP)?;
    let prompt = f.start(&cards[3])?;
    let browse = json!({"dataset":"opening-test","repertoire":"italian","color":"white",
        "fen":chess::fen(&chess::position("")?), "movement":"d2d4"});
    let read = |db: &mut Connection| browse_mistake(db, serde_json::from_value(browse.clone())?);
    let before = f.db.total_changes();
    assert!(read(&mut f.db)?.is_null());
    assert_eq!(f.db.total_changes(), before);
    let correction = f.play(&prompt, "d2d4")?;
    let step = json!({"dataset":"opening-test","run":correction["opening"]["run"],
                      "revision":correction["opening"]["revision"]});
    let command = json!({"step":step,"request":"a".repeat(32),"note":{"text":"Wait","shapes":[]},"expected":0});
    f.db.execute_batch("CREATE TRIGGER deny_note BEFORE INSERT ON mistake_note_receipts
                        BEGIN SELECT RAISE(ABORT,'failed receipt'); END;")?;
    assert!(save_mistake(&mut f.db, serde_json::from_value(command.clone())?).is_err());
    assert_eq!(read(&mut f.db)?["revision"],0);
    f.db.execute_batch("DROP TRIGGER deny_note;")?;
    let receipt = save_mistake(&mut f.db, serde_json::from_value(command.clone())?)?;
    assert_eq!(read(&mut f.db)?["note"]["text"],"Wait");
    let mut stale = command.clone();
    stale["request"] = json!("b".repeat(32));
    stale["step"] = Value::Null;
    stale["browse"] = browse.clone();
    let conflict = save_mistake(&mut f.db, serde_json::from_value(stale.clone())?)?;
    assert_eq!(conflict["status"],"conflict");
    assert_eq!(conflict["note"]["text"],"Wait");
    f.db.execute("UPDATE cards SET answers='[\"d2d4\"]' WHERE id=?1", [&cards[0]])?;
    assert!(read(&mut f.db)?.is_null());
    assert!(mistake(&mut f.db, serde_json::from_value(step)?)?.is_null());
    assert_eq!(save_mistake(&mut f.db, serde_json::from_value(stale)?)?["status"],"unavailable");
    assert_eq!(save_mistake(&mut f.db, serde_json::from_value(command)?)?,receipt);
    assert_eq!(f.assessments()?,1);
    Ok(())
}

#[test]
fn study_is_independent_of_inline_label_columns() -> Result<()> {
    for deny_fresh in [true, false] {
        let mut fixture = Fixture::new()?;
        let cards = fixture.route(&["e2e4"])?;
        fixture.db.flush_prepared_statement_cache();
        fixture.db.authorizer(Some(move |ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read { table_name: "current_opening_catalog_reply", column_name: "study_label" }
                if deny_fresh && ctx.accessor.is_none() => Authorization::Deny,
            AuthAction::Read { table_name: "opening_session_run", column_name: "issued_repertoire_label" }
                => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let issued = fixture.start(&cards[0])?;
        let current = serde_json::to_value(current_at(&fixture.db, fixture.now)?.unwrap())?;
        assert_eq!(current, issued);
        assert!(current["opening"].get("repertoire_label").is_none());
        let accepted = fixture.play(&issued, "e2e4")?;
        assert_eq!(accepted["opening"]["feedback"]["rating"], "Good");
        let before = fixture.db.total_changes();
        assert_eq!(fixture.play(&issued, "e2e4")?, accepted);
        assert_eq!(fixture.db.total_changes(), before);
    }
    Ok(())
}

#[tokio::test]
async fn historical_opening_receipt_obeys_current_disclosure() -> Result<()> {
    use crate::{daily_store, queue_store, review};
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("history.sqlite3");
    let mut db = db::Database::init(&path)?;
    let now = chrono::Utc::now().timestamp();
    catalog::save_opening(
        &db,
        &catalog::OpeningInput {
            name: "Opening".into(),
            color: "white".into(),
            start_at: 0,
            route: chess::Route {
                fen: String::new(),
                moves: vec!["e2e4".into()],
            },
        },
        None,
    )?;
    while !queue_store::seed_batch(&mut db)? {}
    daily_store::prepare_test_day(&mut db, now)?;
    let dataset = db::dataset(&db)?;
    let next = study::Next {
        dataset: Some(dataset.clone()),
        after: None,
    };
    let issued = serde_json::to_value(review::next_at(&mut db, next, now)?.unwrap())?;
    let run = issued["opening"]["run"].as_i64().unwrap();
    let command = |revision, action| Command {
        dataset: dataset.clone(),
        run,
        revision,
        action,
    };
    let play = || command(0, json!({"kind":"play","movement":"e2e4"}));
    let accepted = review::opening_command_at(&mut db, play(), now)?;
    assert_eq!(accepted["view"]["opening"]["feedback"]["moves"][0], "e2e4");
    review::opening_command_at(&mut db, command(1, json!({"kind":"leave"})), now)?;
    db.execute(
        "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
         VALUES('proof','tactic','Preview','white',?1,'root',json_array('e2e4'))",
        [issued["fen"].as_str().unwrap()],
    )?;
    db.execute_batch(
        "INSERT INTO attempts(card_id,issued_answers) VALUES('proof',json_array('e2e4'));
         UPDATE study SET active=last_insert_rowid();",
    )?;
    let writer = crate::writer::Writer::start(db::Database::open(&path)?, None)?;
    let commands = db::interactive::study::opening_line(writer.clone(), path.clone());
    let changes = |writer: crate::writer::Writer| async move {
        writer.study(|db| Ok(db.total_changes())).await
    };
    // The writer may recover the command, but must never reauthorize its
    // projection on the physical write slot.
    writer
        .study(|db| {
            db.flush_prepared_statement_cache();
            db.authorizer(Some(|event: AuthContext<'_>| match event.action {
                AuthAction::Read {
                    table_name: "cards" | "attempts" | "learning" | "opening_session_current",
                    ..
                } | AuthAction::Read {
                    table_name: "opening_session_receipt" | "opening_command_archive",
                    column_name: "reply",
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }));
            Ok(())
        })
        .await?;
    let before = changes(writer.clone()).await?;
    let (release, held) = crate::optional_read::hold_projection(
        &path, crate::optional_read::Reader::OpeningReceipt, (), std::time::Duration::from_secs(5)
    ).await?;
    let leave = || command(1, json!({"kind":"leave"}));
    assert_eq!(
        serde_json::from_slice::<Value>(&commands.execute(leave()).await?)?,
        json!({"dataset":dataset,"run":run,"revision":1,"accepted":true,"code":"view_unavailable"})
    );
    assert!(commands.execute(command(1, json!({"kind":"reveal"}))).await.is_err());
    drop(release);
    held.await??;
    assert_eq!(changes(writer.clone()).await?, before);
    assert!(serde_json::from_slice::<Value>(&commands.execute(leave()).await?)?["view"].is_null());
    let unavailable =
        db::interactive::study::opening_line(writer.clone(), directory.path().join("missing"));
    assert_eq!(
        serde_json::from_slice::<Value>(&unavailable.execute(play()).await?)?,
        json!({"dataset":dataset,"run":run,"revision":0,"accepted":true,"code":"view_unavailable"})
    );
    for archive in [false, true] {
        if archive {
            db.execute_batch(
                "INSERT INTO opening_command_archive SELECT run,revision,action,reply
                 FROM opening_session_receipt WHERE revision=0;
                 DELETE FROM opening_session_receipt WHERE revision=0;",
            )?;
        }
        let writes = changes(writer.clone()).await?;
        assert_eq!(
            serde_json::from_slice::<Value>(&commands.execute(play()).await?)?,
            json!({"dataset":dataset,"run":run,"revision":0,"accepted":true,"code":"opening_answer_withheld"})
        );
        assert_eq!(writes, changes(writer.clone()).await?);
    }
    // The board reached by e4 does not itself reveal a black reply.
    db.execute(
        "UPDATE cards SET color='black',fen=?1,answers=json_array('e7e5') WHERE id='proof'",
        [accepted["view"]["fen"].as_str().unwrap()],
    )?;
    let writes = changes(writer.clone()).await?;
    assert_eq!(serde_json::from_slice::<Value>(&commands.execute(play()).await?)?, accepted);
    // A retained two-ply playback from the very same root does disclose it.
    let mut playback = accepted.clone();
    playback["view"]["opening"]["feedback"]["moves"] = json!(["e2e4", "e7e5"]);
    db.execute(
        "UPDATE opening_command_archive SET reply=?1 WHERE run=?2 AND revision=0",
        (serde_json::to_string(&playback)?, run),
    )?;
    assert_eq!(
        serde_json::from_slice::<Value>(&commands.execute(play()).await?)?["code"],
        "opening_answer_withheld"
    );
    assert_eq!(writes, changes(writer.clone()).await?);
    // A damaged archival projection must not erase acceptance or be parsed
    // on the writer, even when its first byte is invalid JSON.
    db.execute(
        "UPDATE opening_command_archive SET reply=?1 WHERE run=?2 AND revision=0",
        ("!".repeat(crate::optional_read::MAX_JSON + 1), run),
    )?;
    assert_eq!(
        serde_json::from_slice::<Value>(&commands.execute(play()).await?)?,
        json!({"dataset":dataset,"run":run,"revision":0,"accepted":true,"code":"view_unavailable"})
    );
    assert_eq!(writes, changes(writer.clone()).await?);
    let mut oversized = accepted.clone();
    oversized["view"]["title"] = json!("x".repeat(crate::optional_read::MAX_JSON));
    db.execute(
        "UPDATE opening_command_archive SET reply=?1 WHERE run=?2 AND revision=0",
        (serde_json::to_string(&oversized)?, run),
    )?;
    let held = serde_json::from_slice::<Value>(&commands.execute(play()).await?)?;
    assert_eq!(held["code"], "view_unavailable");
    assert_eq!(held["accepted"], true);
    assert!(held.get("view").is_none());
    assert_eq!(writes, changes(writer.clone()).await?);
    // Valid JSON padded past the persisted byte budget must be refused
    // before parsing, even though re-encoding would strip the padding.
    let mut padded = serde_json::to_string(&accepted)?;
    padded.push_str(&" ".repeat(MAX_RECEIPT_BYTES - padded.len()));
    db.execute(
        "UPDATE opening_command_archive SET reply=?1 WHERE run=?2 AND revision=0",
        (format!("{padded} "), run),
    )?;
    let held = serde_json::from_slice::<Value>(&commands.execute(play()).await?)?;
    assert_eq!(held["code"], "view_unavailable");
    let action = serde_json::to_string(&play().action)?;
    db.execute(
        "UPDATE opening_command_archive SET reply=?1,action=?2 WHERE run=?3 AND revision=0",
        (&padded, format!("{action}{}", " ".repeat(MAX_RECEIPT_BYTES)), run),
    )?;
    let error = commands.execute(play()).await.unwrap_err();
    assert!(error.is::<ContextUnavailable>());
    db.execute(
        "UPDATE opening_command_archive SET action=?1 WHERE run=?2 AND revision=0",
        (&action, run),
    )?;
    assert_eq!(writes, changes(writer.clone()).await?);
    db.execute("UPDATE study SET active=NULL", [])?;
    let writes = changes(writer.clone()).await?;
    assert_eq!(serde_json::from_slice::<Value>(&commands.execute(play()).await?)?, accepted);
    assert_eq!(writes, changes(writer.clone()).await?);
    Ok(())
}
