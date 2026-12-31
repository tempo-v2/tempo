//! Explicit Capture acceptance, separate from background publication and Study.
use crate::{catalog, chess, db, full_line::PublishedExercise, full_line_store, tactic_import};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

#[derive(Debug)]
pub enum Rejected {
    Invalid(String),
    Lookup(String),
    Dataset,
    Conflict,
}

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) | Self::Lookup(message) => f.write_str(message),
            Self::Dataset => {
                f.write_str("This capture belongs to another Tempo library. Reopen Capture.")
            }
            Self::Conflict => {
                f.write_str("This capture was already submitted with different content.")
            }
        }
    }
}

impl std::error::Error for Rejected {}

#[derive(Deserialize, Serialize)]
pub struct Command<T> {
    pub dataset: String,
    pub request: String,
    pub input: T,
}

#[derive(Deserialize, Serialize)]
pub struct LichessInput {
    pub id: String,
    pub name: Option<String>,
}

pub struct Key {
    dataset: String,
    request: String,
    fingerprint: String,
}

#[derive(Deserialize)]
pub struct ReceiptQuery {
    pub dataset: String,
}

fn check_request(request: &str) -> Result<()> {
    ensure!(
        request.len() == 36
            && request
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b'-'),
        Rejected::Invalid("Invalid capture request identity.".into())
    );
    Ok(())
}

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct Receipt {
    pub request: String,
    pub id: String,
}

impl Receipt {
    pub(crate) fn detail(&self, connection: &Connection) -> Result<Value> {
        let bytes: String = connection.query_row(
            "SELECT reply FROM tactic_capture_receipts WHERE command=?1 AND card_id=?2
             AND length(CAST(reply AS BLOB))<=2097152",
            (&self.request, &self.id), |row| row.get(0),
        )?;
        let reply: Value = serde_json::from_str(&bytes)?;
        ensure!(reply["id"] == self.id && reply["request"] == self.request
            && reply["puzzle"]["id"] == self.id, Rejected::Conflict);
        Ok(reply)
    }
}

/// Read an accepted receipt by its opaque command address. This also lets a
/// predecessor client recover a command larger than the current write limit.
pub(crate) fn recover(connection: &Connection, dataset: &str, request: &str) -> Result<Option<Receipt>> {
    check_request(request)?;
    ensure!(db::dataset(connection)? == dataset, Rejected::Dataset);
    Ok(connection.query_row(
        "SELECT card_id FROM tactic_capture_receipts WHERE command=?1",
        [request], |row| Ok(Receipt { request: request.to_owned(), id: row.get(0)? }),
    ).optional()?)
}

/// An accepted Capture has an immutable versioned solution binding.
pub fn requires_publication(connection: &Connection, card: &str) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM tactic_capture_receipts WHERE card_id=?1)",
        [card],
        |row| row.get(0),
    )?)
}

impl<T: Serialize> Command<T> {
    pub fn key(&self, operation: &str) -> Result<Key> {
        check_request(&self.request)?;
        let mut hash = blake3::Hasher::new();
        hash.update(operation.as_bytes());
        serde_json::to_writer(&mut hash, &self.input)?;
        Ok(Key {
            dataset: self.dataset.clone(),
            request: self.request.clone(),
            fingerprint: hash.finalize().to_hex().to_string(),
        })
    }
}

impl Key {
    pub(crate) fn request(&self) -> &str {
        &self.request
    }

    pub(crate) fn receipt(&self, connection: &Connection) -> Result<Option<Receipt>> {
        if db::dataset(connection)? != self.dataset {
            return Err(Rejected::Dataset.into());
        }
        let row: Option<(String, String)> = connection
            .query_row(
                "SELECT fingerprint,card_id FROM tactic_capture_receipts WHERE command=?1",
                [&self.request],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        row.map(|(fingerprint, id)| {
            if fingerprint != self.fingerprint {
                return Err(Rejected::Conflict.into());
            }
            Ok(Receipt { request: self.request.clone(), id })
        })
        .transpose()
    }

    #[cfg(test)]
    pub(crate) fn apply(
        &self,
        database: &mut Connection,
        prepared: &tactic_import::Prepared,
    ) -> Result<Value> {
        Ok(serde_json::to_value(self.apply_with(database, prepared, |_, _| Ok(()))?)?)
    }

    pub(crate) fn apply_with(
        &self,
        database: &mut Connection,
        prepared: &tactic_import::Prepared,
        on_accept: impl FnOnce(&rusqlite::Transaction<'_>, &str) -> Result<()>,
    ) -> Result<Receipt> {
        let tx = database.transaction()?;
        if let Some(reply) = self.receipt(&tx)? {
            return Ok(reply);
        }
        let previously_reviewed_ordinary: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM cards c JOIN learning l ON l.card_id=c.id
                WHERE c.id=?1 AND c.tactic_captured=0)",
            [prepared.card_id()], |row| row.get(0),
        )?;
        let puzzle = prepared.publish_intake(&tx, catalog::AuthoredTacticIntake::Capture)?;
        bind_solution(&tx, &puzzle)?;
        let reply = json!({"id":puzzle.id,"puzzle":puzzle,"request":self.request});
        tx.execute(
            "INSERT INTO tactic_capture_receipts(command,fingerprint,card_id,reply) VALUES (?1,?2,?3,?4)",
            params![self.request, self.fingerprint, puzzle.id, serde_json::to_string(&reply)?],
        )?;
        if previously_reviewed_ordinary {
            crate::capture_recall::admit_reviewed(&tx, &puzzle.id)?;
            crate::queue_store::enqueue_capture_recall(&tx, &puzzle.id, chrono::Utc::now().timestamp())?;
        }
        on_accept(&tx, &puzzle.id)?;
        tx.commit()?;
        Ok(Receipt { request: self.request.clone(), id: puzzle.id })
    }
}

pub(crate) fn bind_solution(
    tx: &rusqlite::Transaction<'_>,
    puzzle: &catalog::Tactic,
) -> Result<()> {
    let exercise = PublishedExercise::from_source(
        "capture",
        &puzzle.id,
        "1".to_owned(),
        puzzle.route.clone(),
    )?;
    full_line_store::bind_existing_card(tx, &exercise, &puzzle.id)
}

pub(crate) fn retain_source(
    tx: &rusqlite::Transaction<'_>,
    previous: &str,
    card: &str,
) -> Result<()> {
    tx.execute(
        "UPDATE cards SET tactic_captured=1 WHERE id=?2 AND tactic_captured=0
         AND EXISTS(SELECT 1 FROM cards WHERE id=?1 AND tactic_captured=1)",
        (previous, card),
    )?;
    Ok(())
}

/// Upgrade accepted captures only. Already-issued attempts retain their original mode.
pub fn upgrade_study_solutions(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    let mut query =
        tx.prepare("SELECT DISTINCT card_id FROM tactic_capture_receipts ORDER BY card_id")?;
    for card in query.query_map([], |row| row.get::<_, String>(0))? {
        let card = card?;
        catalog::authored_tactic(tx, &card)
            .and_then(|puzzle| bind_solution(tx, &puzzle))
            .with_context(|| format!("Failed to publish saved Capture solution for card {card}"))?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct LichessReply {
    game: LichessGame,
    puzzle: LichessPuzzle,
}

#[derive(Deserialize)]
struct LichessGame {
    pgn: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LichessPuzzle {
    id: String,
    initial_ply: usize,
    fen: Option<String>,
    solution: Vec<String>,
}

fn prepare_lichess(
    input: &LichessInput,
    reply: LichessReply,
    capture_request: &str,
) -> Result<tactic_import::Prepared> {
    let puzzle = reply.puzzle;
    ensure!(
        puzzle.id == input.id,
        "Lichess returned a different puzzle."
    );
    ensure!(
        !puzzle.solution.is_empty() && puzzle.solution.len() <= chess::MAX_PLIES,
        "Invalid Lichess solution length."
    );
    let game = chess::parse_pgn(&reply.game.pgn, false, 1)?.remove(0)?;
    let plies = game.main.moves.len();
    ensure!(
        plies.checked_sub(1) == Some(puzzle.initial_ply),
        "Lichess setup ply disagrees with its game."
    );
    let board = chess::board_at(&game.main, plies)?;
    if let Some(fen) = puzzle.fen {
        ensure!(
            chess::position_id(&chess::position(&fen)?) == chess::position_id(&board),
            "Lichess setup position disagrees with its game."
        );
    }
    let route = chess::validate_solver_route(chess::Route {
        fen: chess::fen(&board),
        moves: puzzle.solution,
    })?;
    let mut moves = vec![game.main.moves[plies - 1].clone()];
    moves.extend(route.moves.iter().cloned());
    let original = chess::Route {
        fen: chess::fen(&chess::board_at(&game.main, plies - 1)?),
        moves,
    };
    tactic_import::prepare_lichess_provider(
        input
            .name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(&format!("Lichess puzzle {}", input.id)),
        &route,
        &original,
        format!("https://lichess.org/training/{}", input.id),
        capture_request,
    )
}

pub const LOOKUP_DEADLINE: Duration = Duration::from_secs(10);
const MAX_LICHESS_REPLY: usize = 128 * 1024;

pub async fn download_lichess(
    input: &LichessInput,
    capture_request: &str,
) -> Result<tactic_import::Prepared> {
    if !tactic_import::lichess_id(&input.id) {
        return Err(Rejected::Invalid("Enter a five-character Lichess puzzle ID.".into()).into());
    }
    resolve_lichess(input, capture_request)
        .await
        .map_err(|error| Rejected::Lookup(error.to_string()).into())
}

async fn resolve_lichess(
    input: &LichessInput,
    capture_request: &str,
) -> Result<tactic_import::Prepared> {
    let client = reqwest::Client::builder()
        .no_hickory_dns()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(LOOKUP_DEADLINE)
        .build()?;
    let mut response = client
        .get(format!("https://lichess.org/api/puzzle/{}", input.id))
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::USER_AGENT, "Tempo-Lean/puzzle-capture")
        .send()
        .await
        .context("Could not reach Lichess. Try again.")?;
    ensure!(
        response.status().is_success(),
        "Could not load the Lichess puzzle ({}).",
        response.status().as_u16()
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("Could not read the Lichess puzzle. Try again.")?
    {
        ensure!(
            bytes.len() + chunk.len() <= MAX_LICHESS_REPLY,
            "Lichess returned an oversized puzzle."
        );
        bytes.extend(&chunk);
    }
    let reply = serde_json::from_slice(&bytes).context("Lichess returned invalid puzzle data.")?;
    prepare_lichess(input, reply, capture_request)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_capture_and_game_backlogs_share_study_acceptance() -> Result<()> {
        use crate::{
            full_line::Move,
            queue_store::{self, TacticSource},
            review::{self, FullLineSurface},
            study::{Activity, AnswerAction, AnswerIntentV1, Next},
        };
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        let arena = tempfile::tempdir()?;
        let path = arena.path().join("tempo.sqlite3");
        let mut db = db::Database::predecessor(&path, 68)?;
        let dataset = db::dataset(&db)?;
        let command = Command {
            dataset: dataset.clone(),
            request: "00000000-0000-4000-8000-000000000002".into(),
            input: LichessInput {
                id: "PSjmf".into(),
                name: Some("From a game".into()),
            },
        };
        let key = command.key("capture-lichess-id-v1")?;
        let prepared = prepare_lichess(
            &command.input,
            serde_json::from_str(include_str!("../tests/fixtures/lichess-capture-PSjmf.json"))?,
            key.request(),
        )?;
        let capture = key.apply(&mut db, &prepared)?;
        let captured_card = capture["id"].as_str().unwrap();
        drop(db);
        db::Database::migrate_games(&path)?;
        let mut db = db::Database::init(&path)?;
        let now = chrono::Utc::now().timestamp();
        crate::games::test_puzzle_game(
            &db,
            "recorded-game",
            Some(&crate::daily_store::day_at(now)?),
        )?;
        let route = crate::chess::parse_gap_pgn("1. e4 *")?.main;
        let game_card = crate::catalog::apply_tactic(
            &db,
            &crate::catalog::prepare_tactic(crate::catalog::TacticInput {
                name: "Captured",
                route: &route,
                answers: &route.moves,
                source: Some(("recorded-game", 0, "d2d4")),
            })?,
        )?;
        let day = crate::games::archived_source_day(&db, "recorded-game")?;
        crate::catalog::publish_game_puzzle_day(&db, &game_card, day)?;
        db.execute(
            "WITH RECURSIVE series(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM series WHERE n<160)
             INSERT INTO cards(id,kind,title,color,fen,position_id,answers,source_game_id,source_ply)
             SELECT '!held-'||n,kind,title,color,fen,position_id,answers,source_game_id,source_ply
             FROM cards CROSS JOIN series WHERE id=?1",
            [&game_card],
        )?;
        db.execute(
            "INSERT INTO study_card_holds SELECT id,NULL FROM cards WHERE id GLOB '!held-*'",
            [],
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        db.execute("UPDATE new_opening_settings SET tactic_limit=0", [])?;
        crate::daily_store::prepare_test_day(&mut db, now)?;
        let day = crate::daily_store::day_at(now)?;
        queue_store::hold_card(&db, &game_card, "tactic", Some(&day))?;
        assert!(crate::daily_store::tactic_holds_need_release(&db, &day)?);
        let preparing = review::next_requested(
            &mut db,
            (
                Next {
                    after: None,
                    dataset: Some(dataset.clone()),
                },
                Some(TacticSource::Games),
            ),
        )
        .err()
        .expect("expired hold waits for its prepared projection");
        assert!(preparing.is::<crate::queue::Preparing>());
        crate::daily_store::release_tactic_holds(&mut db, &day)?;
        assert!(!crate::daily_store::tactic_holds_need_release(&db, &day)?);
        db.execute("UPDATE study_order_state SET basis=NULL", [])?;
        db.execute("UPDATE cards SET title=CAST(x'ff' AS TEXT)", [])?;
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|event: AuthContext| match event.action {
            AuthAction::Read { table_name, .. }
                if matches!(
                    table_name,
                    "games"
                        | "jobs"
                        | "tactics"
                        | "study_order_entry"
                        | "game_tactic_feedback"
                        | "tactic_capture_receipts"
                        | "new_opening_settings"
                ) =>
            {
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }));
        let next = |after| Next {
            after,
            dataset: Some(dataset.clone()),
        };
        let capture_view =
            review::next_requested(&mut db, (next(None), Some(TacticSource::Captured)))?
                .expect("retained capture is available with daily introductions disabled");
        assert_eq!(
            crate::study_store::test_attempt_card(&db, capture_view.attempt)?,
            captured_card
        );
        let Activity::FullLine { puzzle, .. } = capture_view.activity else {
            panic!("capture must use its published solution");
        };
        assert!(puzzle.solution.is_none());
        let other =
            review::next_requested(&mut db, (next(None), Some(TacticSource::Games)))?.unwrap();
        assert_eq!(other.attempt, capture_view.attempt);
        let movement = |step, played: &str| Move {
            dataset: dataset.clone(),
            play: puzzle.play,
            step,
            played: Some(played.into()),
        };
        let first = review::move_full_line(&mut db, movement(0, "g8g7"), FullLineSurface::Study)?;
        assert!(first.view.result.is_none());
        assert!(crate::db::prior_review(&db, captured_card)?.is_none());
        let completed =
            review::move_full_line(&mut db, movement(2, "f6e5"), FullLineSurface::Study)?;
        assert!(matches!(
            completed.view.result.unwrap().rating,
            crate::learning::Rating::Good
        ));
        let changes = db.total_changes();
        review::move_full_line(&mut db, movement(2, "f6e5"), FullLineSurface::Study)?;
        assert_eq!(db.total_changes(), changes);
        let game_view = review::next_requested(
            &mut db,
            (next(Some(capture_view.attempt)), Some(TacticSource::Games)),
        )?
        .unwrap();
        assert_eq!(
            crate::study_store::test_attempt_card(&db, game_view.attempt)?,
            game_card
        );
        review::answer(
            &mut db,
            AnswerIntentV1 {
                attempt: game_view.attempt,
                dataset: dataset.clone(),
                action: AnswerAction::Play("e2e4".into()),
            },
        )?;
        assert!(
            review::next_requested(
                &mut db,
                (next(Some(game_view.attempt)), Some(TacticSource::Games))
            )?
            .is_none()
        );
        assert!(
            review::next_requested(&mut db, (next(None), Some(TacticSource::Captured)))?.is_none()
        );
        assert!(crate::db::prior_review(&db, captured_card)?.is_none());
        assert!(crate::capture_recall::waiting(&db, captured_card)?);
        assert!(crate::db::prior_review(&db, &game_card)?.is_some());
        Ok(())
    }

    #[test]
    fn promotion_preserves_confirmation_across_earlier_answers() -> Result<()> {
        use crate::{
            queue_store::{self, TacticSource},
            review,
            study::{Activity, AnswerAction, AnswerIntentV1, Next},
        };
        for reveal in [false, true] {
            let files = tempfile::tempdir()?;
            let path = files.path().join("promotion.sqlite");
            let mut db = db::Database::init(&path)?;
            let dataset = db::dataset(&db)?;
            let command = Command::<tactic_import::Input> {
                dataset: dataset.clone(),
                request: "00000000-0000-4000-8000-000000000010".into(),
                input: serde_json::from_value(json!({"pgn":"1. e4 e5 2. Nf3 *"}))?,
            };
            let key = command.key("capture-pgn-v1")?;
            let prepared = tactic_import::fixture(command.input)?;
            let card = tactic_import::apply_authored(&mut db, &prepared)?.id;
            let now = chrono::Utc::now().timestamp();
            db.execute("INSERT INTO learning VALUES(?1,5,3,?2,?3)", (&card, now - 172800, now - 86400))?;
            while !queue_store::seed_batch(&mut db)? {}
            crate::daily_store::prepare_test_day(&mut db, now)?;
            let next = |after| Next { after, dataset: Some(dataset.clone()) };
            let old = review::next(&mut db, next(None))?.expect("ordinary due tactic");
            assert!(matches!(old.activity, Activity::SingleAnswer { .. }));
            let prior = db::learning_snapshot(&db, &card)?;
            guarded_capture(&mut db, &key, &prepared, false, Some(now))?;
            drop(db);
            let mut db = db::Database::init(&path)?;
            let ready = |db: &Connection| -> Result<bool> {
                Ok(db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM capture_recall_candidates
                     WHERE card_id=?1 AND started_at_completion IS NULL)",
                    [&card], |row| row.get(0),
                )?)
            };
            assert!(ready(&db)?);
            assert_eq!(review::next(&mut db, next(None))?.unwrap().attempt, old.attempt);
            let answer = || AnswerIntentV1 {
                attempt: old.attempt, dataset: dataset.clone(),
                action: if reveal { AnswerAction::Reveal } else { AnswerAction::Play("e2e4".into()) },
            };
            let receipt = review::answer(&mut db, answer())?;
            assert_eq!(receipt.missed(), reveal);
            assert!(ready(&db)?, "older answer consumed or postponed the new confirmation");
            assert_eq!(db::learning_snapshot(&db, &card)?, prior);
            let changes = db.total_changes();
            assert_eq!(serde_json::to_value(review::answer(&mut db, answer())?)?, serde_json::to_value(receipt)?);
            assert_eq!(db.total_changes(), changes);
            if reveal {
                review::complete_test_correction(&mut db, &dataset, old.attempt)?;
            }
            let fresh = review::next_requested(
                &mut db, (next(Some(old.attempt)), Some(TacticSource::Captured)),
            )?.expect("new full-line confirmation");
            let Activity::FullLine { puzzle, .. } = fresh.activity else { panic!("missing solution") };
            for (step, played) in [(0, "e2e4"), (2, "g1f3")] {
                let result = review::move_full_line(&mut db, crate::full_line::Move {
                    dataset: dataset.clone(), play: puzzle.play, step, played: Some(played.into()),
                }, review::FullLineSurface::Study)?;
                assert_eq!(result.view.result.is_some(), step == 2);
                assert_eq!(crate::capture_recall::needs_confirmation(&db, &card)?, step == 0);
            }
            assert_ne!(db::learning_snapshot(&db, &card)?, prior);
        }
        Ok(())
    }

    fn guarded_capture(
        db: &mut Connection, key: &Key, prepared: &tactic_import::Prepared, new_card: bool, reviewed: Option<i64>,
    ) -> Result<Receipt> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        // The SQLite update hook does not report WITHOUT ROWID tables.
        // Instrument just those two effect tables with TEMP triggers. Check
        // total_changes as well so no other invisible writes can escape.
        db.execute_batch("DROP TABLE IF EXISTS temp.capture_writes; CREATE TEMP TABLE capture_writes(name TEXT);")?;
        for name in ["capture_recall", "capture_recall_candidates"] {
            for event in ["INSERT", "UPDATE", "DELETE"] {
                db.execute_batch(&format!("CREATE TEMP TRIGGER IF NOT EXISTS count_{event}_{name}
                    AFTER {event} ON main.{name} BEGIN INSERT INTO capture_writes VALUES('{event} {name}'); END;"))?;
            }
        }
        let replay = key.receipt(db)?.is_some();
        db.flush_prepared_statement_cache();
        let changes = db.total_changes();
        let effects = std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::<String,u64>::new()));
        let rows = effects.clone();
        db.update_hook(Some(move |op: rusqlite::hooks::Action, schema: &str, table: &str, _: i64| {
            if schema == "main" {
                *rows.lock().unwrap().entry(format!("{op:?} {table}")).or_default() += 1;
            }
        }));
        db.flush_prepared_statement_cache();
        let mut inserting = false;
        // Exactly one command authentication can read the addressed card.
        // Its optional stored reply is forbidden on this connection.
        let mut receipt_identity = true;
        // Exact child keys emitted by SQLite for the cards parent insert.
        let mut child_keys = [
            ("opening_route_miss", "card"),
            ("game_puzzle_study", "card"),
            ("opening_miss_legacy_basis", "card"),
            ("opening_learning_revision", "card"),
            ("game_puzzle_day", "card"),
            ("opening_pass_issued", "card"),
            ("study_card_annotations", "card"),
            ("study_card_marks", "card"),
            ("study_card_holds", "card"),
            ("opening_reply_job_retirement", "card"),
            ("opening_catalog_reply", "card"),
            ("opening_next_study_day", "card"),
            ("opening_session_run", "target"),
            ("queue_issued", "card_id"),
            ("queue_pending", "card_id"),
            ("daily_new", "card_id"),
            ("opening_priority_introduction", "card_id"),
            ("opening_priority", "target"),
            ("tactic_capture_receipts", "card_id"),
            ("daily_opening_order", "card_id"),
            ("daily_due", "card_id"),
            ("lichess_cards", "card"),
            ("prepared_queue", "card_id"),
            ("opening_order", "card_id"),
            ("attempts", "card_id"),
            ("learning", "card_id"),
        ].into_iter().peekable();
        db.authorizer(Some(move |ctx: AuthContext<'_>| {
            if matches!(ctx.action, AuthAction::Insert { table_name: "cards" }) {
                inserting = new_card && ctx.accessor.is_none();
            }
            let AuthAction::Read { table_name, column_name } = ctx.action else {
                return Authorization::Allow;
            };
            // SQLite checks child keys while preparing the parent INSERT.
            // Only a new card can prepare that statement. Do not allow a
            // direct query before it, a second read or an accessor read.
            if ctx.database_name == Some("main") && inserting && ctx.accessor.is_none()
                && child_keys.peek() == Some(&(table_name, column_name))
            {
                child_keys.next();
                return Authorization::Allow;
            }
            if !inserting && ctx.database_name == Some("main") && ctx.accessor.is_none()
                && (table_name, column_name) == ("tactic_capture_receipts", "card_id")
                && std::mem::take(&mut receipt_identity)
            {
                return Authorization::Allow;
            }
            let allowed = ctx.database_name == Some("main") && (matches!(
                (ctx.accessor, table_name, column_name),
                (None, "cards", "answers" | "capture_order" | "color" | "fen" | "id" | "kind" | "personal_editable" | "position_id" | "retired" | "source_game_id" | "source_ply" | "tactic_captured")
                | (None, "learning", "card_id")
                | (None, "lichess_cards", "card" | "puzzle" | "version")
                | (None, "lichess_versions", "branches" | "fen" | "moves" | "puzzle" | "version")
                | (None, "metadata", "dataset")
                | (None, "tactic_capture_receipts", "command" | "fingerprint")
                | (None, "tactic_import_provenance", "card_id" | "decision_id")
                | (None, "tactics", "game_id" | "game_ply" | "id" | "name" | "retired" | "route" | "source_url")
                | (Some("capture_candidate_availability_update"), "capture_recall_candidate_input", "card_id" | "started_at_completion")
                | (Some("capture_candidate_availability_update"), "capture_recall_candidates", "card_id")
                | (Some("capture_candidate_availability_update") | Some("project_tactic_source"), "prepared_queue", "card_id")
                | (Some("capture_recall_candidate_input"), "capture_recall_start", "card_id" | "started_at_completion")
                | (Some("capture_recall_candidate_input"), "prepared_queue", "active" | "availability_version" | "card_id" | "tactic_hold_until" | "tactic_source")
                | (Some("capture_recall_candidate_input"), "queue_pending", "availability" | "card_id")
                | (Some("capture_recall_start"), "capture_recall", "after_completion" | "card_id")
                | (Some("daily_new_delete"), "daily_new", "committed" | "day" | "generation" | "kind" | "waiting")
                | (Some("daily_new_delete"), "daily_new_size", "day" | "generation" | "kind" | "ready" | "total")
                | (Some("daily_personal_tactic_source"), "cards", "id")
                | (Some("daily_personal_tactic_source"), "daily_clock", "current_day" | "singleton" | "tactics")
                | (Some("daily_personal_tactic_source"), "daily_day", "day" | "high_water" | "tactic_new_head" | "tactics_version")
                | (Some("daily_personal_tactic_source"), "daily_new", "card_id" | "committed" | "day" | "generation")
                | (Some("daily_personal_tactic_source"), "prepared_queue", "active" | "availability_version" | "card_id" | "due_at" | "schedule_version" | "tactic_source")
                | (Some("daily_personal_tactic_source") | Some("study_order_clock") | Some("study_order_game_puzzle_day") | Some("study_order_lanes") | Some("study_order_removal"), "study_order_state", "basis" | "captured_revision" | "revision" | "singleton")
                | (Some("project_tactic_source"), "cards", "id" | "kind" | "source_game_id" | "source_ply" | "tactic_captured")
                | (Some("record_tactic_capture"), "cards", "id" | "tactic_captured")
                | (Some("record_tactic_capture"), "tactic_capture_receipts", "card_id")
                | (Some("study_order_clock"), "daily_clock", "current_day" | "openings" | "personal_tactics" | "tactics")
                | (Some("study_order_game_puzzle_day"), "daily_clock", "coverage" | "current_day" | "singleton")
                | (Some("study_order_game_puzzle_day"), "daily_day", "day" | "due_head")
                | (Some("study_order_game_puzzle_day"), "prepared_queue", "active" | "due_at" | "game_played_day" | "tactic_hold_until" | "tactic_source")
                | (Some("study_order_lanes") | Some("study_order_removal"), "daily_clock", "current_day")
                | (Some("study_order_lanes"), "daily_day", "day")
                | (Some("study_order_removal"), "daily_day", "day" | "opening_new_head" | "tactic_new_head")
                | (Some("study_order_removal"), "daily_new", "committed" | "day" | "generation" | "kind")
            ) || (inserting && matches!(
                (ctx.accessor, table_name, column_name),
                (Some("book_reply_insert"), "cards", "id" | "retired")
                | (Some("book_reply_insert"), "daily_clock", "authoring")
                | (Some("book_reply_insert") | Some("opening_catalog_card_insert"), "opening_catalog_head", "color" | "generation" | "repertoire")
                | (Some("book_reply_insert"), "opening_catalog_reply", "card" | "color" | "generation" | "quarantined" | "repertoire")
                | (Some("capture_candidate_availability_insert") | Some("capture_candidate_pending_insert"), "capture_recall_candidate_input", "card_id" | "started_at_completion")
                | (Some("capture_candidate_availability_insert") | Some("queue_issued_release") | Some("queue_pending_release") | Some("queue_pending_reserve"), "prepared_queue", "card_id")
                | (Some("capture_candidate_pending_delete"), "capture_recall_candidates", "card_id")
                | (Some("capture_candidate_pending_delete") | Some("capture_candidate_pending_insert") | Some("queue_issued_release") | Some("queue_pending_release") | Some("queue_pending_reserve") | Some("queue_work_invalidate"), "queue_pending", "card_id")
                | (Some("capture_recall_outstanding"), "capture_recall", "card_id")
                | (Some("daily_available_insert"), "daily_clock", "openings" | "personal_tactics" | "sequence" | "tactics")
                | (Some("daily_available_insert"), "prepared_queue", "active" | "card_id" | "due_at" | "kind" | "tactic_source")
                | (Some("opening_catalog_card_insert"), "cards", "color" | "id" | "kind" | "opening_retired" | "position_id" | "quarantined" | "repertoire_id")
                | (Some("opening_catalog_card_insert"), "coverage_revision", "repertoire" | "revision")
                | (Some("opening_study_branches_changed_replies"), "coverage_revision", "revision")
                | (Some("opening_study_branches_changed_replies") | Some("opening_study_branches_new_replies"), "opening_study_branch_basis", "source")
                | (Some("prepare_card"), "cards", "id" | "kind" | "opening_retired" | "quarantined" | "source_game_id" | "source_ply" | "tactic_captured")
                | (Some("queue_issued_release") | Some("queue_pending_release") | Some("queue_work_invalidate"), "queue_issued", "card_id")
                | (Some("queue_work_invalidate"), "capture_recall_outstanding", "card_id")
                | (Some("queue_work_invalidate"), "cards", "id")
                | (Some("queue_work_invalidate"), "prepared_queue", "active" | "availability_version" | "card_id" | "kind" | "tactic_source")
                | (Some("study_order_pending_delete") | Some("study_order_pending_insert"), "study_order_state", "basis" | "captured_revision" | "revision" | "singleton")
            )));
            let allowed = allowed || (reviewed.is_some() && ctx.database_name == Some("main")
                && matches!((ctx.accessor, table_name, column_name),
                    (None, "prepared_queue", "active" | "availability_version" | "card_id" | "due_at" | "kind" | "reserved" | "tactic_hold_until" | "tactic_source")
                    | (None, "queue_issued", "card_id")
                    | (None, "queue_pending", "available_after" | "card_id" | "immediate" | "obligation")
                    | (Some("capture_candidate_marker_insert"), "capture_recall", "card_id")
                    | (Some("capture_candidate_marker_insert"), "capture_recall_candidate_input", "card_id" | "started_at_completion")
                    | (Some("capture_candidate_pending_insert"), "capture_recall_candidate_input", "card_id" | "started_at_completion")
                    | (Some("capture_candidate_pending_insert"), "queue_pending", "card_id")
                    | (Some("capture_candidate_pending_update"), "capture_recall_candidate_input", "card_id" | "started_at_completion")
                    | (Some("capture_candidate_pending_update"), "capture_recall_candidates", "card_id")
                    | (Some("capture_candidate_pending_update"), "queue_pending", "card_id")
                    | (Some("capture_grant_start"), "capture_grant", "card_id")
                    | (Some("capture_grant_start"), "capture_recall", "card_id")
                    | (Some("queue_pending_replaced_focus"), "queue_pending", "accepted_at" | "availability" | "available_after" | "card_id" | "obligation" | "opening_focus")
                    | (Some("queue_pending_reserve"), "prepared_queue", "card_id")
                    | (Some("queue_pending_reserve"), "queue_pending", "card_id")
                    | (Some("study_order_pending_insert"), "study_order_state", "basis" | "captured_revision" | "revision" | "singleton")
                    | (Some("study_order_pending_update"), "study_order_state", "basis" | "captured_revision" | "revision" | "singleton")));
            if allowed { Authorization::Allow } else {
                eprintln!("Denied Capture read: {ctx:?}");
                Authorization::Deny
            }
        }));
        assert!(db.prepare("SELECT card_id FROM attempts").is_err());
        assert!(db.prepare("SELECT active FROM study").is_err());
        if new_card {
            let mut ticks = 0;
            db.progress_handler(100, Some(move || { ticks += 1; ticks > 100 }));
        }
        let reply = match reviewed {
            Some(now) => key.apply_with(db, prepared, |tx, id| crate::queue_store::prepend_capture(tx, id, now)),
            None => key.apply_with(db, prepared, |_, _| Ok(())),
        };
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        if new_card { db.progress_handler(0, None::<fn() -> bool>); }
        db.update_hook(None::<fn(rusqlite::hooks::Action, &str, &str, i64)>);
        let mut actual = effects.lock().unwrap();
        let mut writes = db.prepare("SELECT name FROM capture_writes")?;
        let mut logged = 0;
        for name in writes.query_map([], |r| r.get::<_,String>(0))? {
            *actual.entry(name?).or_default() += 1;
            logged += 1;
        }
        assert_eq!(db.total_changes() - changes, actual.values().sum::<u64>() + logged);
        let expected: &[(&str,u64)] = if replay || reply.is_err() {
            &[]
        } else if new_card {
            &[
                ("SQLITE_INSERT cards", 1),
                ("SQLITE_INSERT lichess_cards", 1),
                ("SQLITE_INSERT lichess_versions", 1),
                ("SQLITE_INSERT prepared_queue", 1),
                ("SQLITE_INSERT tactic_capture_receipts", 1),
                ("SQLITE_INSERT tactic_import_provenance", 1),
                ("SQLITE_INSERT tactics", 1),
                ("SQLITE_UPDATE cards", 1),
                ("SQLITE_UPDATE daily_clock", 1),
                ("SQLITE_UPDATE prepared_queue", 1),
            ]
        } else if reviewed.is_some() {
            &[
                ("INSERT capture_recall", 1),
                ("INSERT capture_recall_candidates", 1),
                ("SQLITE_INSERT lichess_cards", 1),
                ("SQLITE_INSERT lichess_versions", 1),
                ("SQLITE_INSERT queue_pending", 1),
                ("SQLITE_INSERT tactic_capture_receipts", 1),
                ("SQLITE_UPDATE cards", 1),
                ("SQLITE_UPDATE prepared_queue", 2),
                ("SQLITE_UPDATE study_order_state", 1),
            ]
        } else {
            &[
                ("SQLITE_INSERT tactic_capture_receipts", 1),
                ("SQLITE_UPDATE cards", 1),
                ("SQLITE_UPDATE daily_clock", 1),
                ("SQLITE_UPDATE daily_day", 1),
                ("SQLITE_UPDATE prepared_queue", 1),
                ("SQLITE_UPDATE study_order_state", 1),
            ]
        };
        let expected = expected.iter().map(|(name,count)| (name.to_string(), *count)).collect::<std::collections::BTreeMap<_,_>>();
        assert_eq!(*actual, expected, "Capture wrote outside its addressed effect set");
        reply
    }

    #[test]
    fn same_publication_promotion_accepts_without_using_the_earlier_review() -> Result<()> {
        for reopen in [false, true] {
            promote_during_full_line(reopen)?;
        }
        Ok(())
    }

    fn promote_during_full_line(reopen: bool) -> Result<()> {
        use crate::{queue_store, review, study::{Activity, Next}};
        let files = tempfile::tempdir()?;
        let path = files.path().join("same-publication.sqlite");
        let mut db = db::Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        let command = Command::<tactic_import::Input> {
            dataset: dataset.clone(),
            request: "00000000-0000-4000-8000-000000000011".into(),
            input: serde_json::from_value(json!({"pgn":"1. e4 e5 2. Nf3 *"}))?,
        };
        let key = command.key("capture-pgn-v1")?;
        let prepared = tactic_import::fixture(command.input)?;
        // The same publication made by replacing a noncaptured personal tactic.
        let tx = db.transaction()?;
        let puzzle = prepared.publish(&tx)?;
        bind_solution(&tx, &puzzle)?;
        tx.commit()?;
        let now = chrono::Utc::now().timestamp();
        while !queue_store::seed_batch(&mut db)? {}
        crate::daily_store::prepare_test_day(&mut db, now)?;
        let active = review::next(&mut db, Next { after: None, dataset: Some(dataset.clone()) })?
            .expect("ordinary full-line review");
        let Activity::FullLine { puzzle: issued, .. } = active.activity else { panic!("missing solution") };
        let movement = |step, played: &str| crate::full_line::Move {
            dataset: dataset.clone(), play: issued.play, step, played: Some(played.into()),
        };
        review::move_full_line(&mut db, movement(0, "e2e4"), review::FullLineSurface::Study)?;
        if reopen {
            drop(db);
            db = db::Database::init(&path)?;
        }
        // Direct reads, code run by a trigger, and trigger reads through
        // a view must all be denied. Each rejected save rolls back.
        db.execute_batch("CREATE TEMP VIEW hidden_attempt AS SELECT active FROM study")?;
        for sql in ["SELECT active FROM study", "SELECT active FROM hidden_attempt"] {
            db.execute_batch(&format!(
                "CREATE TEMP TRIGGER inspect_study BEFORE INSERT ON main.tactic_capture_receipts
                 BEGIN {sql}; END;"
            ))?;
            let denied = guarded_capture(&mut db, &key, &prepared, false, None).unwrap_err();
            assert!(matches!(denied.downcast_ref::<rusqlite::Error>(),
                Some(rusqlite::Error::SqliteFailure(error, _))
                    if error.code == rusqlite::ErrorCode::AuthorizationForStatementDenied
            ), "{denied:#}");
            assert!(key.receipt(&db)?.is_none());
            db.execute_batch("DROP TRIGGER temp.inspect_study")?;
        }
        db.execute_batch("DROP VIEW temp.hidden_attempt")?;
        let saved = guarded_capture(&mut db, &key, &prepared, false, None)?;
        let changes = db.total_changes();
        assert_eq!(guarded_capture(&mut db, &key, &prepared, false, None)?, saved);
        assert_eq!(db.total_changes(), changes);
        let finish = movement(2, "g1f3");
        let result = review::move_full_line(&mut db, finish, review::FullLineSurface::Study)?;
        assert!(matches!(result.view.result.unwrap().rating, crate::learning::Rating::Good));
        assert!(crate::capture_recall::needs_confirmation(&db, &puzzle.id)?);
        assert!(!crate::capture_recall::waiting(&db, &puzzle.id)?);
        assert!(db::learning_snapshot(&db, &puzzle.id)?.is_none());
        let changes = db.total_changes();
        review::move_full_line(&mut db, movement(2, "g1f3"), review::FullLineSurface::Study)?;
        assert_eq!(db.total_changes(), changes);
        let fresh = review::next_requested(&mut db, (
            Next { after: Some(active.attempt), dataset: Some(dataset.clone()) },
            Some(queue_store::TacticSource::Captured),
        ))?.expect("newly captured puzzle");
        assert!(crate::capture_recall::granted(&db, &puzzle.id, fresh.attempt)?);

        // A genuinely new publication uses the same permissions even while
        // another capture has an active, grant-bearing review.
        let new_command = Command::<tactic_import::Input> {
            dataset: dataset.clone(),
            request: "00000000-0000-4000-8000-000000000012".into(),
            input: serde_json::from_value(json!({"pgn":"1. d4 d5 2. c4 *"}))?,
        };
        let new_key = new_command.key("capture-pgn-v1")?;
        let new_card = tactic_import::fixture(new_command.input)?;
        assert!(!db.query_row("SELECT EXISTS(SELECT 1 FROM cards WHERE id=?1)",
            [new_card.card_id()], |row| row.get::<_,bool>(0))?);
        // A child-table scan would exceed the VM budget by itself.
        db.execute("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<10000)
                    INSERT INTO attempts(card_id) SELECT ?1 FROM n", [&puzzle.id])?;
        let added = guarded_capture(&mut db, &new_key, &new_card, true, None)?;
        assert_eq!(added.id, new_card.card_id());
        let before_replay = db.total_changes();
        assert_eq!(guarded_capture(&mut db, &new_key, &new_card, false, None)?, added);
        assert_eq!(db.total_changes(), before_replay);
        assert!(crate::capture_recall::granted(&db, &puzzle.id, fresh.attempt)?);
        let Activity::FullLine { puzzle: issued, .. } = fresh.activity else { panic!("missing solution") };
        for (step, played) in [(0, "e2e4"), (2, "g1f3")] {
            review::move_full_line(&mut db, crate::full_line::Move {
                dataset: dataset.clone(), play: issued.play, step, played: Some(played.into()),
            }, review::FullLineSurface::Study)?;
        }
        assert!(crate::capture_recall::waiting(&db, &puzzle.id)?);
        assert!(!crate::capture_recall::granted(&db, &puzzle.id, fresh.attempt)?);
        Ok(())
    }

    #[test]
    fn capturing_an_existing_reviewed_tactic_requires_confirmation() -> Result<()> {
        let files = tempfile::tempdir()?;
        let mut db = db::Database::init(&files.path().join("promoted.sqlite"))?;
        let command = Command {
            dataset: db::dataset(&db)?,
            request: "00000000-0000-4000-8000-000000000009".into(),
            input: LichessInput { id: "PSjmf".into(), name: None },
        };
        let key = command.key("capture-lichess-id-v1")?;
        let prepared = prepare_lichess(
            &command.input,
            serde_json::from_str(include_str!("../tests/fixtures/lichess-capture-PSjmf.json"))?,
            key.request(),
        )?;
        let tx = db.transaction()?;
        let card = prepared.publish(&tx)?.id;
        tx.execute("INSERT INTO learning VALUES(?1,5,3,10,9999999999)", [&card])?;
        tx.commit()?;
        let before = db::learning_snapshot(&db, &card)?;
        key.apply(&mut db, &prepared)?;
        assert_eq!(before, db::learning_snapshot(&db, &card)?);
        assert!(crate::capture_recall::needs_confirmation(&db, &card)?);
        assert!(db.query_row("SELECT EXISTS(SELECT 1 FROM queue_pending WHERE card_id=?1)",
            [&card], |row| row.get::<_, bool>(0))?);
        Ok(())
    }

    #[test]
    fn official_lichess_payload_starts_after_setup_and_retains_all_solution_moves() -> Result<()> {
        const RESPONSE: &str = include_str!("../tests/fixtures/lichess-capture-PSjmf.json");
        let arena = tempfile::tempdir()?;
        let mut db = db::Database::init(&arena.path().join("capture.sqlite3"))?;
        let command = Command {
            dataset: db::dataset(&db)?,
            request: "00000000-0000-4000-8000-000000000001".to_owned(),
            input: LichessInput {
                id: "PSjmf".into(),
                name: None,
            },
        };
        let key = command.key("capture-lichess-id-v1")?;
        let prepared = prepare_lichess(
            &command.input,
            serde_json::from_str(RESPONSE)?,
            key.request(),
        )?;
        let receipt = key.apply_with(&mut db, &prepared, |_, _| Ok(()))?;
        let reply = receipt.detail(&db)?;
        assert_eq!(
            reply["puzzle"]["source_url"],
            "https://lichess.org/training/PSjmf"
        );
        assert_eq!(
            reply["puzzle"]["route"]["fen"],
            "5rk1/p4p2/5qpR/1R1Q4/3PK3/4P1P1/P1r2PP1/8 b - - 2 27"
        );
        assert_eq!(
            reply["puzzle"]["route"]["moves"],
            json!(["g8g7", "d5e5", "f6e5"])
        );
        assert_eq!(key.receipt(&db)?, Some(receipt));
        let mismatch = LichessInput {
            id: "00008".into(),
            name: None,
        };
        assert!(
            prepare_lichess(&mismatch, serde_json::from_str(RESPONSE)?, key.request()).is_err()
        );
        let mut invalid: LichessReply = serde_json::from_str(RESPONSE)?;
        invalid.puzzle.solution[0] = "a1a8".into();
        assert!(prepare_lichess(&command.input, invalid, key.request()).is_err());
        Ok(())
    }
}
