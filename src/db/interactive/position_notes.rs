//! Compose addressed Study and archived-position capabilities for explicit notes.
use super::{Command, Query, Writer};
use crate::{
    catalog, db, games,
    optional_read::Reader,
    position_notes::{self, Error, Key, Save, View},
    study::Conflict,
    study_store,
    writer::Unavailable,
};
use anyhow::{Result, ensure};
use rusqlite::Connection;
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

pub(crate) fn game(database: PathBuf) -> Query<(String, Key), View> {
    Query {
        database,
        slot: Reader::PositionNotes,
        read: read_game,
    }
}

fn read_game(db: &mut Connection, (dataset, key): (String, Key)) -> Result<View> {
    let tx = db.transaction()?;
    check_dataset(&tx, &dataset)?;
    check_game(&tx, &key)?;
    position_notes::read(&tx, key)
}

pub(crate) fn study(database: PathBuf) -> Query<(String, i64), View> {
    Query {
        database,
        slot: Reader::PositionNotes,
        read: read_study,
    }
}

fn read_study(db: &mut Connection, (dataset, attempt): (String, i64)) -> Result<View> {
    let tx = db.transaction()?;
    let key = answered_address(&tx, &dataset, attempt)?;
    position_notes::read(&tx, key)
}

pub(crate) fn study_address(database: PathBuf) -> Query<(String, i64), Key> {
    Query {
        database,
        slot: Reader::PositionNotes,
        read: read_study_address,
    }
}

fn read_study_address(db: &mut Connection, (dataset, attempt): (String, i64)) -> Result<Key> {
    let tx = db.transaction()?;
    answered_address(&tx, &dataset, attempt)
}

fn answered_address(db: &Connection, dataset: &str, attempt: i64) -> Result<Key> {
    check_dataset(db, dataset)?;
    let card = study_store::answered_tactic(db, attempt)?.ok_or(Error::Missing)?;
    let catalog::TacticOrigin { game, ply, position } =
        catalog::tactic_origin(db, &card)?.ok_or(Error::Missing)?;
    let withheld = crate::study_disclosure::withheld_opening_positions(db)?;
    crate::study_disclosure::check_opening_positions(&[position], &withheld)?;
    let key = Key { game, ply };
    key.validate()?;
    Ok(key)
}

pub(crate) fn save(writer: Writer) -> Command<(Key, Save, Instant), View> {
    Command {
        writer,
        apply: save_game,
    }
}

fn check_dataset(db: &Connection, dataset: &str) -> Result<()> {
    ensure!(db::dataset(db)? == dataset, Conflict::Dataset);
    Ok(())
}

fn check_game(db: &Connection, key: &Key) -> Result<()> {
    key.validate()?;
    ensure!(
        games::has_archived_move(db, &key.game, key.ply)?,
        Error::Missing
    );
    Ok(())
}

fn save_game(db: &mut Connection, (key, save, deadline): (Key, Save, Instant)) -> Result<View> {
    key.validate()?;
    save.validate()?;
    ensure!(Instant::now() < deadline, Unavailable);
    let original_wait: u64 = db.pragma_query_value(None, "busy_timeout", |row| row.get(0))?;
    db.busy_timeout(Duration::ZERO)?;
    let result = (|| {
        let tx = db.transaction()?;
        check_dataset(&tx, &save.dataset)?;
        if let Some(replay) = position_notes::replay(&tx, &key, &save)? {
            return Ok(replay);
        }
        check_game(&tx, &key)?;
        let view = position_notes::apply(&tx, key, save)?;
        ensure!(Instant::now() < deadline, Unavailable);
        tx.commit()?;
        Ok(view)
    })();
    db.busy_timeout(Duration::from_millis(original_wait))?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::Runtime,
        chess,
        db::Database,
        review,
        study::{AnswerAction, AnswerIntentV1},
    };
    use axum::http::StatusCode;
    use serde_json::{Value, json};
    use std::sync::Arc;

    #[tokio::test]
    async fn game_and_answered_study_share_only_the_addressed_private_note() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("dataset.sqlite");
        let mut db = Database::predecessor(&path, 55)?;
        Database::add_card_action_fixture(&db)?;
        let dataset = db::dataset(&db)?;
        let add_game = |db: &Connection, opponent| -> Result<String> {
            let pgn = format!("[White \"Learner\"]\n[Black \"{opponent}\"]\n\n1. e4 e5 1/2-1/2");
            let parsed = chess::parse_pgn(&pgn, false, 1)?.remove(0);
            let game = games::archive_game(parsed?, "Learner")?;
            let games::Acceptance::Added(id) = games::accept_game(db, &game)? else {
                panic!("Expected a new archive position");
            };
            Ok(id)
        };
        let game = add_game(&db, "First opponent")?;
        let unrelated = add_game(&db, "Second opponent")?;
        let route = chess::Route {
            fen: chess::fen(&chess::position("")?),
            moves: vec!["d2d4".into()],
        };
        let card = catalog::apply_tactic(
            &db,
            &catalog::prepare_tactic(catalog::TacticInput {
                name: "Saved finding",
                route: &route,
                answers: &route.moves,
                source: Some((&game, 0, "e2e4")),
            })?,
        )?;
        study_store::issue(&db, Some((&card, "tactic")))?;
        let unanswered = study_store::state(&db)?.unwrap();
        study_store::issue(&db, Some((&card, "tactic")))?;
        let answered = study_store::state(&db)?.unwrap();
        review::answer(
            &mut db,
            AnswerIntentV1 {
                dataset: dataset.clone(),
                attempt: answered,
                action: AnswerAction::Play("d2d4".into()),
            },
        )?;
        let before = serde_json::to_value(study_store::current(&db)?)?;
        Database::remove_card_action_fixture(&db)?;
        drop(db);
        Database::migrate_games(&path)?;
        let db = Database::init(&path)?;
        assert_eq!(db::dataset(&db)?, dataset);
        assert_eq!(serde_json::to_value(study_store::current(&db)?)?, before);
        let app = Arc::new(Runtime::new(
            path.clone(),
            crate::writer::Writer::start(db, None)?,
            None,
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let router = crate::router(dir.path(), address.port(), app);
        let service = tokio::spawn(async move { axum::serve(listener, router).await });
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()?;
        let base = format!("http://{address}/api");
        let study_note = format!("{base}/study/notes/{answered}?dataset={dataset}");
        let study_address = format!("{base}/study/notes/{answered}/address?dataset={dataset}");
        let game_note = format!("{base}/games/archive/{game}/notes/0");
        assert_eq!(
            client
                .get(format!(
                    "{base}/study/notes/{unanswered}/address?dataset={dataset}"
                ))
                .send()
                .await?
                .status(),
            StatusCode::NOT_FOUND,
        );
        let other_note = format!("{base}/games/archive/{unrelated}/notes/0?dataset={dataset}");
        assert_eq!(
            client
                .get(format!("{base}/study/notes/{unanswered}?dataset={dataset}"))
                .send()
                .await?
                .status(),
            StatusCode::NOT_FOUND,
        );
        assert_eq!(
            client
                .get(format!(
                    "{base}/games/archive/{game}/notes/2?dataset={dataset}"
                ))
                .send()
                .await?
                .status(),
            StatusCode::NOT_FOUND,
        );
        let empty = client.get(&study_note).send().await?.error_for_status()?;
        assert_eq!(
            empty.headers()[axum::http::header::CACHE_CONTROL],
            "no-store"
        );
        assert_eq!(empty.json::<Value>().await?["revision"], 0);
        let intent = |n: u8, revision, text| json!({"dataset":dataset,"request":format!("{n:032x}"),"revision":revision,"text":text});
        let first = intent(1, 0, "Check the other knight.\n...Nxa1 gxf6");
        let saved = client
            .post(&game_note)
            .json(&first)
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        assert_eq!(saved["revision"], 1);
        let expected_address = Key {
            game: game.clone(),
            ply: 0,
        };
        assert_eq!(
            client
                .get(&study_address)
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?,
            serde_json::to_value(&expected_address)?
        );

        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let mut reader = Database::open(&path)?;
        reader.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name: "position_notes" | "position_note_receipts",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        assert_eq!(
            read_study_address(&mut reader, (dataset.clone(), answered))?,
            expected_address
        );
        assert!(read_study(&mut reader, (dataset.clone(), answered)).is_err());
        assert_eq!(
            client
                .get(&study_note)
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?,
            saved
        );
        let stale = client
            .post(&game_note)
            .json(&intent(2, 0, "Old edit"))
            .send()
            .await?;
        assert_eq!(stale.status(), StatusCode::CONFLICT);
        assert_eq!(stale.json::<Value>().await?["code"], "note_conflict");
        let edited = client
            .post(&game_note)
            .json(&intent(3, 1, "Keep the clean win."))
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        assert_eq!(edited["revision"], 2);
        assert_eq!(
            client
                .post(&game_note)
                .json(&first)
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?,
            saved
        );
        assert_eq!(
            client
                .get(&study_note)
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?,
            edited
        );
        assert_eq!(
            client
                .get(other_note)
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?["text"],
            ""
        );
        let after = client
            .get(format!("{base}/study"))
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        assert_eq!(after, before);

        // An answered attempt is an address, not a continuing grant to
        // disclose the answer in Study. Games keeps its independent address.
        use crate::contrast_content::{Board, Pair};
        let board = |fen: &str, answer: &str| Board {
            position: chess::position_id(&chess::position(fen).unwrap()),
            fen: fen.into(), answer: answer.into(), version: "v1".into(),
            repertoire: "book".into(), confused: false, epoch: 1, reset: 1,
        };
        let matching = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 9 22";
        let different = "rnbqkbnr/ppp1pppp/8/3p4/3P4/8/PPP1PPPP/RNBQKBNR w KQkq - 0 2";
        let other = "rnbqkbnr/pppp1ppp/8/4p3/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2";
        let peer = Database::open(&path)?;
        study_store::issue(&peer, None)?;
        let mut leaks = Vec::new();
        for (first, blocked) in [(different, false), (matching, true)] {
            let pair = Pair {
                id: format!("pair-{blocked}"), evidence: "issued".into(), color: "white".into(),
                boards: [board(first, "g1f3"), board(other, "b1c3")],
            };
            let prompt = crate::contrast::issue(&peer, &pair)?;
            let id = &prompt["id"];
            for revision in 0..=2usize {
                for (name, path, expected) in [
                    ("address", &study_address, serde_json::to_value(&expected_address)?),
                    ("text", &study_note, edited.clone()),
                ] {
                    let response = client.get(path).send().await?;
                    if blocked && revision < 2 {
                        if response.status().is_success() {
                            leaks.push((revision, name));
                        } else {
                            assert_eq!(response.status(), StatusCode::CONFLICT);
                            assert_eq!(response.json::<Value>().await?["code"], "opening_answer_withheld");
                        }
                    } else {
                        assert_eq!(response.error_for_status()?.json::<Value>().await?, expected);
                    }
                }
                let archived = client.get(format!("{game_note}?dataset={dataset}")).send().await?;
                assert_eq!(archived.error_for_status()?.json::<Value>().await?, edited);
                let mut command = json!({"dataset":dataset,"practice":false,"id":id,"revision":revision});
                if revision < 2 {
                    let fen = &prompt["boards"][revision]["fen"];
                    let answer = &pair.boards.iter().find(|b| *fen == b.fen).unwrap().answer;
                    command["side"] = json!(revision);
                    command["movement"] = json!(answer);
                } else {
                    command["finish"] = json!(true);
                }
                crate::contrast::command(&peer, command, Ok(vec![]))?;
            }
        }
        assert!(leaks.is_empty(), "blind Study disclosed an earlier note: {leaks:?}");

        service.abort();
        Ok(())
    }
}
