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

/// Read an accepted receipt by its opaque command address. This also lets a
/// predecessor client recover a command larger than the current write limit.
pub fn recover(connection: &Connection, dataset: &str, request: &str) -> Result<Option<Value>> {
    check_request(request)?;
    ensure!(db::dataset(connection)? == dataset, Rejected::Dataset);
    let reply: Option<String> = connection
        .query_row(
            "SELECT reply FROM tactic_capture_receipts WHERE command=?1",
            [request],
            |row| row.get(0),
        )
        .optional()?;
    Ok(reply
        .map(|reply| serde_json::from_str(&reply))
        .transpose()?)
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

    pub(crate) fn receipt(&self, connection: &Connection) -> Result<Option<Value>> {
        if db::dataset(connection)? != self.dataset {
            return Err(Rejected::Dataset.into());
        }
        let row: Option<(String, String)> = connection
            .query_row(
                "SELECT fingerprint,reply FROM tactic_capture_receipts WHERE command=?1",
                [&self.request],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        row.map(|(fingerprint, reply)| {
            if fingerprint != self.fingerprint {
                return Err(Rejected::Conflict.into());
            }
            Ok(serde_json::from_str(&reply)?)
        })
        .transpose()
    }

    #[cfg(test)]
    pub(crate) fn apply(
        &self,
        database: &mut Connection,
        prepared: &tactic_import::Prepared,
    ) -> Result<Value> {
        self.apply_with(database, prepared, |_, _| Ok(()))
    }

    pub(crate) fn apply_with(
        &self,
        database: &mut Connection,
        prepared: &tactic_import::Prepared,
        on_accept: impl FnOnce(&rusqlite::Transaction<'_>, &str) -> Result<()>,
    ) -> Result<Value> {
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
        Ok(reply)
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
            key.apply_with(&mut db, &prepared, |tx, id| queue_store::prepend_capture(tx, id, now))?;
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

    #[test]
    fn same_publication_promotion_accepts_without_using_the_earlier_review() -> Result<()> {
        use crate::{queue_store, review, study::{Activity, Next}};
        let files = tempfile::tempdir()?;
        let mut db = db::Database::init(&files.path().join("same-publication.sqlite"))?;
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
        // Capture admission must not even inspect the active Study play.
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read { table_name: "study" | "study_work" | "attempts" | "lichess_plays", .. }
                if ctx.accessor.is_none() => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let saved = key.apply(&mut db, &prepared)?;
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        let changes = db.total_changes();
        assert_eq!(key.apply(&mut db, &prepared)?, saved);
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
        let reply = key.apply(&mut db, &prepared)?;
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
        assert_eq!(key.receipt(&db)?, Some(reply));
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
