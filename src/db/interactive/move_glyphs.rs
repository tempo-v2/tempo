use super::Query;
use crate::{
    db, full_line_store, move_glyphs, opening_line, optional_read::Reader, study, study_store,
};
use anyhow::Result;
use rusqlite::Connection;
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    Study,
    Puzzle,
    Opening,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Address {
    pub dataset: String,
    pub step: i64,
}

pub(crate) type Input = (Kind, i64, Address);

pub(crate) fn query(database: PathBuf) -> Query<Input, Option<move_glyphs::View>> {
    Query {
        database,
        slot: Reader::MoveGlyphs,
        read,
    }
}

fn read(db: &mut Connection, (kind, id, address): Input) -> Result<Option<move_glyphs::View>> {
    let tx = db.transaction()?;
    study::check_dataset(Some(&address.dataset), &db::dataset(&tx)?)?;
    let disclosed = match kind {
        Kind::Study if address.step == 0 && full_line_store::for_review(&tx, id)?.is_none() => {
            study_store::glyph_move(&tx, id)?
        }
        Kind::Puzzle if address.step >= 0 => {
            full_line_store::glyph_move(&tx, id, address.step as usize)?
        }
        Kind::Opening => opening_line::glyph_move(&tx, id, address.step)?,
        _ => None,
    };
    disclosed
        .map(|movement| move_glyphs::read(&tx, movement))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chess,
        db::Database,
        review,
        study::{AnswerAction, AnswerIntentV1},
    };
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use serde_json::json;

    #[test]
    fn settled_address_discloses_evidence_and_answer_never_reads_it() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("db");
        let mut db = Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        let fen = chess::fen(&chess::position("")?);
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES('glyph','tactic','','white',?1,?2,'[\"e2e4\"]')",
            (&fen, chess::position_id(&chess::position(&fen)?)),
        )?;
        study_store::issue(&db, Some(("glyph", "tactic")))?;
        let attempt = study_store::state(&db)?.unwrap();
        db.execute(
            "INSERT INTO move_glyph_evidence(fen,rules,engine,glyphs) VALUES (?1,1,'test',?2)",
            (
                &fen,
                json!({"e2e4":["white_better"],"f2f3":["blunder"]}).to_string(),
            ),
        )?;
        let key = || {
            (
                Kind::Study,
                attempt,
                Address {
                    dataset: dataset.clone(),
                    step: 0,
                },
            )
        };
        let mut reader = Database::read_with_busy_timeout(&path, std::time::Duration::ZERO)?;
        reader.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read { table_name, .. }
                if ![
                    "metadata",
                    "cards",
                    "attempts",
                    "lichess_plays",
                    "move_glyph_evidence",
                    "move_glyph_sacrifice",
                ]
                .contains(&table_name) =>
            {
                Authorization::Deny
            }
            AuthAction::Insert { .. } | AuthAction::Update { .. } | AuthAction::Delete { .. } => {
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }));
        assert!(read(&mut reader, key())?.is_none());
        db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read {
                table_name: "move_glyph_evidence" | "move_glyph_batch" | "move_glyph_sacrifice",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let answer = || AnswerIntentV1 {
            dataset: dataset.clone(),
            attempt,
            action: AnswerAction::Play("f2f3".into()),
        };
        let receipt = serde_json::to_value(review::answer(&mut db, answer())?)?;
        assert_eq!(
            serde_json::to_value(review::answer(&mut db, answer())?)?,
            receipt
        );
        assert_eq!(
            serde_json::to_value(read(&mut reader, key())?)?,
            json!({"move":["white_better"],"played":["blunder"]})
        );
        Ok(())
    }
}
