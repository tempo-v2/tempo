//! Issued comparisons. The application applies the returned first assessment in
//! the same writer transaction as the attempt and immutable command receipt.
//! No discovery, repertoire, Queue or Learning access during play or resume.
use crate::{chess, contrast_content::Pair, db, practice::Purpose};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug)]
pub(crate) struct Conflict;

impl std::fmt::Display for Conflict {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("This comparison or move is no longer available.")
    }
}
impl std::error::Error for Conflict {}

#[derive(Debug)]
pub(crate) struct Withheld;
impl std::fmt::Display for Withheld {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("Finish the active Study exercise before revealing these replies.")
    }
}
impl std::error::Error for Withheld {}

fn check_disclosure(positions: &[String; 2], withheld: Result<Vec<String>>) -> Result<()> {
    let blocked = withheld?;
    ensure!(!positions.iter().any(|p| blocked.contains(p)), Withheld);
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct Board {
    fen: String,
    answer: String,
    position: String,
    version: String,
    confused: bool,
    #[serde(default)]
    source: Option<(String, i64)>,
}

#[derive(Serialize, Deserialize)]
struct Issued {
    key: String,
    evidence: String,
    color: String,
    boards: [Board; 2],
}

impl Issued {
    fn new(pair: &Pair) -> Self {
        let mut boards = pair.boards.each_ref().map(|b| Board {
            fen: b.fen.clone(),
            answer: b.answer.clone(),
            position: b.position.clone(),
            version: b.version.clone(),
            confused: b.confused,
            source: Some((b.repertoire.clone(), b.epoch)),
        });
        if rand::random() {
            boards.swap(0, 1);
        }
        Self {
            key: pair.id.clone(),
            evidence: pair.evidence.clone(),
            color: pair.color.clone(),
            boards,
        }
    }

    fn validate(&self) -> Result<()> {
        let [a, b] = &self.boards;
        ensure!(
            !self.key.is_empty() && a.position != b.position && a.answer != b.answer,
            Conflict
        );
        for board in &self.boards {
            let position = chess::strict_position(&board.fen)?;
            ensure!(
                !board.version.is_empty()
                    && chess::position_id(&position) == board.position
                    && chess::color_name(position.turn()) == self.color
                    && chess::uci(chess::parse_move(&position, &board.answer)?) == board.answer,
                Conflict
            );
        }
        Ok(())
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Progress {
    played: [Option<String>; 2],
    corrected: [bool; 2],
    #[serde(default)]
    surrendered: bool,
}

struct Attempt {
    practice: bool,
    id: i64,
    revision: u8,
    issued: Issued,
    progress: Progress,
}

impl Attempt {
    fn positions(&self) -> [String; 2] {
        self.issued
            .boards
            .each_ref()
            .map(|board| board.position.clone())
    }

    fn graded(&self) -> bool {
        self.progress.surrendered || self.progress.played.iter().all(Option::is_some)
    }

    fn correct(&self, side: usize) -> bool {
        chess::answer_matches(
            std::slice::from_ref(&self.issued.boards[side].answer),
            self.progress.played[side].as_deref(),
        )
    }

    fn passed(&self) -> bool {
        self.correct(0) && self.correct(1)
    }

    fn complete(&self) -> bool {
        self.graded() && (0..2).all(|i| self.correct(i) || self.progress.corrected[i])
    }

    fn play(&mut self, side: usize, movement: &str) -> Result<Option<bool>> {
        ensure!(side < 2 && matches!(movement.len(), 4 | 5), Conflict);
        let board = &self.issued.boards[side];
        let position = chess::strict_position(&board.fen)?;
        let canonical = chess::uci(chess::parse_move(&position, movement).map_err(|_| Conflict)?);
        ensure!(canonical == movement, Conflict);
        if self.graded() {
            ensure!(
                !self.correct(side) && !self.progress.corrected[side] && movement == board.answer,
                Conflict
            );
            self.progress.corrected[side] = true;
            return Ok(None);
        }
        ensure!(self.progress.played[side].is_none(), Conflict);
        self.progress.played[side] = Some(canonical);
        Ok(self.graded().then(|| self.passed()))
    }

    fn view(&self) -> Result<Value> {
        let mut boards = Vec::with_capacity(2);
        for (i, board) in self.issued.boards.iter().enumerate() {
            let mut visible = json!({"fen":board.fen,"legal":[]});
            if let Some(played) = &self.progress.played[i] {
                visible["played"] = json!(played);
            } else {
                visible["legal"] = json!(chess::legal(&chess::strict_position(&board.fen)?));
            }
            if self.graded() {
                if self.progress.played[i].is_none() {
                    visible["surrendered"] = json!(true);
                    visible["legal"] = json!([]);
                }
                visible["answer"] = json!(board.answer);
                visible["correct"] = json!(self.correct(i));
                visible["corrected"] = json!(self.progress.corrected[i]);
                visible["confused"] = json!(board.confused);
                if !self.correct(i) && !self.progress.corrected[i] {
                    visible["legal"] = json!([board.answer]);
                }
            }
            boards.push(visible);
        }
        let mut view = json!({"id":self.id,"practice":self.practice,"revision":self.revision,"color":self.issued.color,
                              "boards":boards,"phase":"prompt"});
        if self.graded() {
            view["passed"] = json!(self.passed());
            view["phase"] = json!(if self.complete() {
                "complete"
            } else {
                "correction"
            });
        }
        Ok(view)
    }
}

fn insert(
    db: &Connection,
    issued: Issued,
    practice: bool,
    manual: Option<(&str, &str)>,
) -> Result<Value> {
    issued.validate()?;
    let progress = Progress::default();
    let (request, address) = manual.unzip();
    let id = db.query_row(
        "INSERT INTO contrast_attempt(request,address,issued,progress,practice) VALUES(?1,?2,?3,?4,?5) RETURNING id",
        (request,address,serde_json::to_string(&issued)?,serde_json::to_string(&progress)?,practice),
        |r| r.get::<_,i64>(0),
    )?;
    if !practice {
        ensure!(db.execute("UPDATE study SET comparison=?1 WHERE singleton=1 AND comparison IS NULL AND active IS NULL", [id])?==1, Conflict);
    }
    Attempt {
        practice,
        id,
        revision: 0,
        issued,
        progress,
    }
    .view()
}

pub(crate) fn issue(db: &Connection, pair: &Pair) -> Result<Value> {
    insert(db, Issued::new(pair), false, None)
}

fn read(db: &Connection, id: i64) -> Result<Attempt> {
    read_attempt(db, id, false)
}
fn read_attempt(db: &Connection, id: i64, history: bool) -> Result<Attempt> {
    let (revision, issued, progress, practice) = db
        .query_row(
            "SELECT revision,issued,progress,practice FROM contrast_attempt
         WHERE id=?1 AND (closed=0 OR ?2)",
            (id, history),
            |r| {
                Ok((
                    r.get(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, bool>(3)?,
                ))
            },
        )
        .optional()?
        .ok_or(Conflict)?;
    Ok(Attempt {
        practice,
        id,
        revision,
        issued: serde_json::from_str(&issued)?,
        progress: serde_json::from_str(&progress)?,
    })
}

fn active(db: &Connection) -> Result<Option<Attempt>> {
    db.query_row(
        "SELECT comparison FROM study WHERE singleton=1 AND comparison IS NOT NULL",
        [],
        |r| r.get(0),
    )
    .optional()?
    .map(|id| {
        let attempt = read(db, id)?;
        ensure!(!attempt.practice, Conflict);
        Ok(attempt)
    })
    .transpose()
}

pub(crate) fn current(db: &Connection) -> Result<Option<Value>> {
    active(db)?.map(|a| a.view()).transpose()
}

pub(crate) fn blind_positions(db: &Connection) -> Result<Option<(i64, Vec<String>)>> {
    Ok(active(db)?.filter(|a| !a.graded()).map(|a| {
        (
            a.id,
            a.issued.boards.into_iter().map(|b| b.position).collect(),
        )
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Start {
    dataset: String,
    request: String,
    pub(crate) address: Value,
}

pub(crate) enum Practice {
    Resume(Value),
    Start(Start),
}

/// New daily submissions never need visibility facts. Manual play and the
/// replay of a previously disclosed reply must respect today's blind activity.
pub(crate) fn needs_disclosure(db: &Connection, input: &Value) -> Result<bool> {
    let id = input["id"].as_i64().ok_or(Conflict)?;
    let revision = input["revision"]
        .as_u64()
        .filter(|n| *n <= 4)
        .ok_or(Conflict)?;
    db.query_row(
        "SELECT practice OR EXISTS(
           SELECT 1 FROM contrast_receipt
           WHERE attempt=?1 AND revision=?2 AND disclosure IS NOT NULL)
         FROM contrast_attempt WHERE id=?1",
        (id, revision),
        |r| r.get(0),
    )
    .optional()?
    .ok_or_else(|| Conflict.into())
}

/// The request is also the resume address. A retained attempt never consults
/// fresh authoring, and a closed request cannot create another attempt.
pub(crate) fn practice(
    db: &Connection,
    input: Value,
    withheld: Result<Vec<String>>,
) -> Result<Practice> {
    let input: Start = serde_json::from_value(input).map_err(|_| Conflict)?;
    db::check_dataset(db, &input.dataset)?;
    ensure!(
        uuid::Uuid::parse_str(&input.request).is_ok() && input.request.len() == 36,
        Conflict
    );
    let address = serde_json::to_string(&input.address)?;
    ensure!(address.len() <= 4096, Conflict);
    let saved = db
        .query_row(
            "SELECT id,address,closed FROM contrast_attempt WHERE request=?1 AND practice=1",
            [&input.request],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, bool>(2)?,
                ))
            },
        )
        .optional()?;
    let view = if let Some((id, original, closed)) = saved {
        ensure!(address == original, Conflict);
        if closed {
            Value::Null
        } else {
            let attempt = read(db, id)?;
            if attempt.graded()
                && let Err(error) = check_disclosure(&attempt.positions(), withheld)
            {
                let revision = attempt.revision.checked_sub(1).ok_or(Conflict)?;
                let saved: String = db.query_row(
                    "SELECT reply FROM contrast_receipt WHERE attempt=?1 AND revision=?2",
                    (id, revision),
                    |r| r.get(0),
                )?;
                return Ok(Practice::Resume(
                    confirm_again(&serde_json::from_str(&saved)?, &input.dataset, id, revision)
                        .ok_or(error)?,
                ));
            }
            attempt.view()?
        }
    } else {
        return Ok(Practice::Start(input));
    };
    Ok(Practice::Resume(
        json!({"dataset":input.dataset,"contrast":view}),
    ))
}

pub(crate) fn start(db: &Connection, input: Start, pair: &Pair) -> Result<Value> {
    let address = serde_json::to_string(&input.address)?;
    let view = insert(
        db,
        Issued::new(pair),
        true,
        Some((&input.request, &address)),
    )?;
    Ok(json!({"dataset":input.dataset,"contrast":view}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    dataset: String,
    practice: bool,
    id: i64,
    revision: u8,
    side: Option<usize>,
    movement: Option<String>,
    finish: Option<bool>,
    surrender: Option<bool>,
}

// Only the receipt of a committed manual Again carries this marker. Older
// ungraded receipts and correction replies cannot attest to a schedule change.
fn confirm_again(reply: &Value, dataset: &str, id: i64, revision: u8) -> Option<Value> {
    (reply["accepted_again"] == true).then(|| {
        json!({
            "dataset": dataset, "status": "accepted_again_withheld", "id": id, "revision": revision
        })
    })
}

type Outcome = (Value, Option<(String, String, bool)>);

pub(crate) fn command(
    db: &Connection,
    input: Value,
    withheld: Result<Vec<String>>,
) -> Result<Outcome> {
    let payload = serde_json::to_string(&input)?;
    ensure!(payload.len() <= 1024, Conflict);
    let input: Command = serde_json::from_value(input).map_err(|_| Conflict)?;
    db::check_dataset(db, &input.dataset)?;
    let id = input.id;
    let saved = db
        .query_row(
            "SELECT command,reply,disclosure FROM contrast_receipt WHERE attempt=?1 AND revision=?2",
            (id, input.revision),
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?,r.get::<_,Option<String>>(2)?)),
        )
        .optional()?;
    if let Some((saved, reply, disclosure)) = saved {
        ensure!(saved == payload, Conflict);
        let reply: Value = serde_json::from_str(&reply)?;
        if let Some(positions) = disclosure
            && let Err(error) = check_disclosure(&serde_json::from_str(&positions)?, withheld)
        {
            return Ok((
                confirm_again(&reply, &input.dataset, id, input.revision).ok_or(error)?,
                None,
            ));
        }
        return Ok((reply, None));
    }
    let mut attempt = read(db, input.id)?;
    ensure!(
        attempt.practice == input.practice && attempt.revision == input.revision,
        Conflict
    );
    let (view, verdict) = match (input.finish, input.side, input.movement, input.surrender) {
        (None, None, None, Some(true)) if !attempt.graded() => {
            attempt.progress.surrendered = true;
            attempt.revision += 1;
            (attempt.view()?, Some(false))
        }
        (Some(true), None, None, None) if attempt.complete() => (Value::Null, None),
        (None, Some(side), Some(movement), None) => {
            let result = attempt.play(side, &movement)?;
            attempt.revision += 1;
            (attempt.view()?, result)
        }
        _ => return Err(Conflict.into()),
    };
    let purpose = if attempt.practice {
        Purpose::Practice
    } else {
        Purpose::Learning
    };
    let assessment = verdict
        .filter(|&passed| purpose.grades(passed))
        .map(|passed| {
            (
                attempt.issued.key.clone(),
                attempt.issued.evidence.clone(),
                passed,
            )
        });
    let disclosure = if attempt.graded() && input.finish.is_none() {
        let positions = attempt.positions();
        if attempt.practice {
            check_disclosure(&positions, withheld)?;
        }
        Some(serde_json::to_string(&positions)?)
    } else {
        None
    };
    ensure!(
        db.execute(
            "UPDATE contrast_attempt SET progress=?1,revision=revision+1,closed=?2
         WHERE id=?3 AND revision=?4 AND closed=0",
            (
                serde_json::to_string(&attempt.progress)?,
                view.is_null(),
                id,
                input.revision
            ),
        )? == 1,
        Conflict
    );
    if !attempt.practice && view.is_null() {
        ensure!(
            db.execute(
                "UPDATE study SET comparison=NULL WHERE singleton=1 AND comparison=?1",
                [id]
            )? == 1,
            Conflict
        );
    }
    let mut reply = json!({"dataset":input.dataset,"contrast":view});
    if attempt.practice && verdict == Some(false) && assessment.is_some() {
        reply["accepted_again"] = json!(true);
    }
    db.execute(
        "INSERT INTO contrast_receipt(attempt,revision,command,reply,disclosure) VALUES(?1,?2,?3,?4,?5)",
        (id, input.revision, payload, serde_json::to_string(&reply)?,disclosure),
    )?;
    Ok((reply, assessment))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database() -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE study(singleton INTEGER PRIMARY KEY,active INTEGER); INSERT INTO study VALUES(1,NULL); CREATE TABLE metadata(dataset TEXT); INSERT INTO metadata VALUES ('test');",
        )?;
        db.execute_batch(include_str!("contrast.sql"))?;
        db.execute_batch(crate::db::PAIR_PURPOSE)?;
        Ok(db)
    }

    fn pair() -> Issued {
        let board = |fen: &str, answer: &str| Board {
            position: chess::position_id(&chess::position(fen).unwrap()),
            version: "v1".into(),
            fen: fen.into(),
            answer: answer.into(),
            confused: true,
            source: None,
        };
        Issued {
            key: "pair-v1".into(),
            evidence: "issued-evidence".into(),
            color: "white".into(),
            boards: [
                board(
                    "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1",
                    "g1f3",
                ),
                board(
                    "rnbqkb1r/pppppppp/5n2/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 2",
                    "b1c3",
                ),
            ],
        }
    }

    fn play(id: i64, revision: u8, side: usize, movement: &str) -> Value {
        json!({"id":id,"practice":false,"revision":revision,"side":side,"movement":movement,"dataset":"test"})
    }

    fn no_visibility_read() -> Result<Vec<String>> {
        anyhow::bail!("Unavailable visibility")
    }
    fn resume(db: &Connection, input: Value, withheld: Result<Vec<String>>) -> Result<Value> {
        let Practice::Resume(reply) = practice(db, input, withheld)? else {
            panic!("lost attempt")
        };
        Ok(reply)
    }

    fn assert_blind(view: &Value) {
        assert_eq!(view["phase"], "prompt");
        assert!(view.get("passed").is_none());
        for board in view["boards"].as_array().unwrap() {
            for key in [
                "answer",
                "version",
                "correct",
                "corrected",
                "confused",
                "position",
                "repertoire",
            ] {
                assert!(board.get(key).is_none(), "{key} present before grading");
            }
        }
    }

    #[test]
    fn surrender_preserves_played_side_and_requires_real_correction() -> Result<()> {
        let db = database()?;
        let id = insert(&db, pair(), false, None)?["id"].as_i64().unwrap();
        command(&db, play(id, 0, 0, "g1f3"), no_visibility_read())?;
        assert!(analysis_boards(&db, id, |_, _, _| unreachable!()).is_err());
        let give_up =
            json!({"id":id,"practice":false,"revision":1,"dataset":"test","surrender":true});
        let (reply, grade) = command(&db, give_up.clone(), no_visibility_read())?;
        assert_eq!(grade.unwrap().2, false);
        assert_eq!(reply["contrast"]["boards"][0]["correct"], true);
        assert_eq!(reply["contrast"]["boards"][1]["surrendered"], true);
        assert_eq!(reply["contrast"]["phase"], "correction");
        assert_eq!(command(&db, give_up, Ok(vec![]))?, (reply, None));
        assert_eq!(analysis_boards(&db, id, |_, _, _| unreachable!())?.len(), 2);
        let (corrected, grade) = command(&db, play(id, 2, 1, "b1c3"), no_visibility_read())?;
        assert_eq!(grade, None);
        assert_eq!(corrected["contrast"]["phase"], "complete");
        Ok(())
    }

    #[test]
    fn both_orders_grade_once_and_replay_blind_receipts() -> Result<()> {
        let db = database()?;
        let moves = ["g1f3", "b1c3"];
        for first in 0..2 {
            for mask in 0..4 {
                let view = insert(&db, pair(), false, None)?;
                let id = view["id"].as_i64().unwrap();
                assert_blind(&view);
                let choice = |i: usize| moves[if mask & (1 << i) == 0 { i } else { 1 - i }];
                assert!(command(&db, play(id, 0, first, "a1a8"), no_visibility_read()).is_err());
                let one = play(id, 0, first, choice(first));
                let (locked, grade) = command(&db, one.clone(), no_visibility_read())?;
                assert_eq!(grade, None);
                assert_blind(&locked["contrast"]);
                assert_eq!(current(&db)?.unwrap(), locked["contrast"]);
                assert_eq!(blind_positions(&db)?.unwrap().1.len(), 2);
                assert!(
                    command(&db, play(id, 1, first, choice(first)), no_visibility_read()).is_err()
                );
                assert!(
                    command(
                        &db,
                        play(id, 0, 1 - first, choice(1 - first)),
                        no_visibility_read()
                    )
                    .is_err()
                );

                let two = play(id, 1, 1 - first, choice(1 - first));
                assert!(!needs_disclosure(&db, &two)?);
                let (graded, result) = command(&db, two.clone(), no_visibility_read())?;
                assert_eq!(
                    result,
                    Some(("pair-v1".into(), "issued-evidence".into(), mask == 0))
                );
                assert_eq!(graded["contrast"]["passed"], mask == 0);
                assert!(blind_positions(&db)?.is_none());
                let mut revision = 2;
                let finish = |revision: u8| json!({"dataset":"test","id":id,"practice":false,"revision":revision,"finish":true});
                for side in 0..2 {
                    let board = &graded["contrast"]["boards"][side];
                    assert_eq!(board["answer"], moves[side]);
                    let missed = choice(side) != moves[side];
                    assert_eq!(board["correct"], !missed);
                    if missed {
                        assert!(command(&db, finish(revision), no_visibility_read()).is_err());
                        assert!(
                            command(
                                &db,
                                play(id, revision, side, choice(side)),
                                no_visibility_read()
                            )
                            .is_err()
                        );
                        let correct = play(id, revision, side, moves[side]);
                        let (reply, grade) = command(&db, correct.clone(), no_visibility_read())?;
                        assert_eq!(grade, None);
                        assert_eq!(current(&db)?.unwrap(), reply["contrast"]);
                        assert_eq!(reply["contrast"]["boards"][side]["corrected"], true);
                        assert_eq!(reply["contrast"]["passed"], false);
                        assert_eq!(command(&db, correct, Ok(vec![]))?, (reply, None));
                        revision += 1;
                    }
                }
                assert_eq!(current(&db)?.unwrap()["phase"], "complete");
                let end = command(&db, finish(revision), no_visibility_read())?;
                assert_eq!(end, (json!({"dataset":"test","contrast":null}), None));
                assert!(current(&db)?.is_none());
                let writes = db.total_changes();
                assert_eq!(command(&db, one, no_visibility_read())?, (locked, None));
                assert!(needs_disclosure(&db, &two)?);
                assert!(
                    command(
                        &db,
                        two.clone(),
                        Ok(vec![pair().boards[0].position.clone()])
                    )
                    .unwrap_err()
                    .is::<Withheld>()
                );
                assert_eq!(command(&db, two, Ok(vec![]))?, (graded, None));
                assert_eq!(command(&db, finish(revision), no_visibility_read())?, end);
                assert_eq!(db.total_changes(), writes);
            }
        }
        Ok(())
    }

    #[test]
    fn purpose_survives_request_changes_and_withheld_replay() -> Result<()> {
        let db = database()?;
        let request = "070eb76e-cf82-42c0-8831-5225ef8de451";
        let start = json!({"dataset":"test","request":request,"address":{}});
        let manual = insert(&db, pair(), true, Some((request, "{}")))?;
        let id = manual["id"].as_i64().unwrap();
        db.execute(
            "UPDATE contrast_attempt SET request=NULL,address=NULL WHERE id=?1",
            [id],
        )?;
        let mut first = play(id, 0, 0, "g1f3");
        first["practice"] = json!(true);
        assert!(needs_disclosure(&db, &first)?);
        assert_eq!(command(&db, first, Ok(vec![]))?.1, None);
        let mut second = play(id, 1, 1, "b1c3");
        second["practice"] = json!(true);
        assert_eq!(command(&db, second, Ok(vec![]))?.1, None);
        let id = insert(&db, pair(), true, Some((request, "{}")))?["id"]
            .as_i64()
            .unwrap();
        let give_up =
            json!({"dataset":"test","id":id,"practice":true,"revision":0,"surrender":true});
        let (saved, grade) = command(&db, give_up.clone(), Ok(vec![]))?;
        assert!(!grade.unwrap().2);
        let daily = insert(&db, pair(), false, None)?;
        db.execute(
            "UPDATE contrast_attempt SET request=?1,address='{}' WHERE id=?2",
            (
                "070eb76e-cf82-42c0-8831-5225ef8de452",
                daily["id"].as_i64().unwrap(),
            ),
        )?;
        assert_eq!(current(&db)?.unwrap(), daily);
        let withheld = || Ok(blind_positions(&db)?.unwrap().1);
        let writes = db.total_changes();
        let confirmation =
            json!({"dataset":"test","status":"accepted_again_withheld","id":id,"revision":0});
        assert_eq!(
            command(&db, give_up.clone(), withheld())?,
            (confirmation.clone(), None)
        );
        assert_eq!(resume(&db, start.clone(), withheld())?, confirmation);
        assert_eq!(db.total_changes(), writes);
        let daily_id = daily["id"].as_i64().unwrap();
        command(&db, play(daily_id, 0, 0, "g1f3"), no_visibility_read())?;
        assert!(
            command(&db, play(daily_id, 1, 1, "b1c3"), no_visibility_read())?
                .1
                .unwrap()
                .2
        );
        assert_eq!(
            resume(&db, start, Ok(vec![]))?["contrast"],
            saved["contrast"]
        );
        assert_eq!(command(&db, give_up, Ok(vec![]))?, (saved, None));
        Ok(())
    }

    #[test]
    fn practice_is_isolated() -> Result<()> {
        let db = database()?;
        let daily = insert(&db, pair(), false, None)?;
        let request = "070eb76e-cf82-42c0-8831-5225ef8de451";
        let address = json!({"positions":["a","b"]});
        let start = json!({"dataset":"test","request":request,"address":address});
        let Practice::Start(token) = practice(&db, start.clone(), no_visibility_read())? else {
            panic!("unexpected resume")
        };
        let data = pair();
        let published = Pair {
            id: data.key,
            evidence: String::new(),
            color: data.color,
            boards: data.boards.map(|board| crate::contrast_content::Board {
                answer: board.answer,
                version: board.version,
                fen: board.fen,
                position: board.position,
                confused: true,
                epoch: 1,
                reset: 1,
                repertoire: "book".into(),
            }),
        };
        let manual = super::start(&db, token, &published)?["contrast"].clone();
        let first = if manual["boards"][0]["fen"] == published.boards[0].fen {
            0
        } else {
            1
        };
        let id = manual["id"].as_i64().unwrap();
        assert!(id > 0);
        assert_eq!(manual["practice"], true);
        assert_eq!(daily["practice"], false);
        let mut one = play(id, 0, first, "g1f3");
        let mut wrong = play(daily["id"].as_i64().unwrap(), 0, 0, "g1f3");
        wrong["practice"] = json!(true);
        let writes = db.total_changes();
        assert!(needs_disclosure(&db, &one)?);
        assert!(!needs_disclosure(&db, &wrong)?);
        assert!(command(&db, one.clone(), no_visibility_read()).is_err());
        assert!(command(&db, wrong, no_visibility_read()).is_err());
        assert_eq!(db.total_changes(), writes);
        one["practice"] = json!(true);
        let (locked, _) = command(&db, one, no_visibility_read())?;
        assert_eq!(resume(&db, start.clone(), no_visibility_read())?, locked);
        let mut conflicting = start.clone();
        conflicting["address"] = Value::Null;
        assert!(resume(&db, conflicting, no_visibility_read()).is_err());
        let mut two = play(id, 1, 1 - first, "b1c3");
        two["practice"] = json!(true);
        assert!(needs_disclosure(&db, &two)?);
        let blocked = command(&db, two.clone(), Ok(blind_positions(&db)?.unwrap().1));
        assert!(blocked.unwrap_err().is::<Withheld>());
        assert_eq!(current(&db)?.unwrap(), daily);
        assert_eq!(resume(&db, start.clone(), no_visibility_read())?, locked);
        command(
            &db,
            play(daily["id"].as_i64().unwrap(), 0, 0, "g1f3"),
            no_visibility_read(),
        )?;
        command(
            &db,
            play(daily["id"].as_i64().unwrap(), 1, 1, "b1c3"),
            no_visibility_read(),
        )?;
        let before = current(&db)?;
        let (graded, result) = command(&db, two.clone(), Ok(vec![]))?;
        assert_eq!(result, None);
        let mut wrong_replay = two.clone();
        wrong_replay["practice"] = json!(false);
        assert!(command(&db, wrong_replay, Ok(vec![])).is_err());
        let withheld = || Ok(vec![pair().boards[0].position.clone()]);
        assert!(
            command(&db, two.clone(), withheld())
                .unwrap_err()
                .is::<Withheld>()
        );
        assert!(
            resume(&db, start.clone(), withheld())
                .unwrap_err()
                .is::<Withheld>()
        );
        assert_eq!(command(&db, two, Ok(vec![]))?, (graded, None));
        let finish = json!({"dataset":"test","id":id,"practice":true,"revision":2,"finish":true});
        let (closed, _) = command(&db, finish, no_visibility_read())?;
        assert_eq!(resume(&db, start, no_visibility_read())?, closed);
        assert_eq!(current(&db)?, before);
        Ok(())
    }

    #[test]
    fn failed_receipt_rolls_back_grade_and_preserves_issued_answers() -> Result<()> {
        let mut db = database()?;
        let view = insert(&db, pair(), false, None)?;
        let id = view["id"].as_i64().unwrap();
        let (locked, _) = command(&db, play(id, 0, 0, "g1f3"), no_visibility_read())?;
        let answer = play(id, 1, 1, "b1c3");
        let tx = db.transaction()?;
        tx.execute_batch("CREATE TEMP TRIGGER refuse BEFORE INSERT ON contrast_receipt BEGIN SELECT RAISE(ABORT,'refuse'); END;")?;
        assert!(command(&tx, answer.clone(), no_visibility_read()).is_err());
        tx.rollback()?;
        assert_eq!(current(&db)?.unwrap(), locked["contrast"]);
        assert_eq!(
            command(&db, answer.clone(), no_visibility_read())?.1,
            Some(("pair-v1".into(), "issued-evidence".into(), true))
        );
        db.execute("UPDATE metadata SET dataset='other'", [])?;
        assert!(
            command(&db, answer, no_visibility_read())
                .unwrap_err()
                .is::<db::DatasetMismatch>()
        );
        Ok(())
    }
}

pub(crate) fn analysis_boards(
    db: &Connection,
    id: i64,
    card_id: fn(&str, &str, &str) -> String,
) -> Result<Vec<crate::study::AnalysisDecision>> {
    let attempt = read_attempt(db, id, true)?;
    ensure!(!attempt.practice && attempt.graded(), Conflict);
    Ok(attempt
        .issued
        .boards
        .into_iter()
        .map(|b| {
            let target = b.source.as_ref().map(|(book, epoch)| {
                (
                    card_id(book, &b.position, &b.version),
                    crate::card_revision::opening_version(*epoch, &b.version),
                )
            });
            crate::study::AnalysisDecision {
                route: chess::Route {
                    fen: b.fen,
                    moves: vec![b.answer],
                },
                ply: 0,
                color: attempt.issued.color.clone(),
                target,
                repertoire: b.source.map(|(id, _)| id),
            }
        })
        .collect())
}
