//! Private user text anchored to one recorded position in Games.
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Invalid,
    Missing,
    Conflict,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Invalid => "Enter a note of at most 4,096 UTF-8 bytes.",
            Self::Missing => "A recorded game position is unavailable for this note.",
            Self::Conflict => "This note changed. Reload it before saving again.",
        })
    }
}
impl std::error::Error for Error {}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Key {
    pub game: String,
    pub ply: usize,
}

impl Key {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.game.is_empty() && self.game.len() <= 256 && self.ply < crate::chess::MAX_PLIES,
            Error::Missing
        );
        Ok(())
    }
}

#[derive(Deserialize)]
pub struct Query {
    pub dataset: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Save {
    pub dataset: String,
    pub request: String,
    pub revision: i64,
    pub text: String,
}

impl Save {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.request.len() == 32
                && self
                    .request
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                && (0..i64::MAX).contains(&self.revision)
                && self.text.len() <= 4096
                && !self.text.contains('\0'),
            Error::Invalid
        );
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct View {
    game: String,
    ply: usize,
    revision: i64,
    text: String,
}

pub fn read(db: &Connection, key: Key) -> Result<View> {
    let (revision, text) = db
        .query_row(
            "SELECT revision,text FROM position_notes WHERE game=?1 AND ply=?2",
            params![key.game, key.ply],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .unwrap_or_default();
    Ok(View {
        game: key.game,
        ply: key.ply,
        revision,
        text,
    })
}

pub fn replay(db: &Transaction<'_>, key: &Key, save: &Save) -> Result<Option<View>> {
    let receipt: Option<View> = db
        .query_row(
            "SELECT game,ply,revision,text FROM position_note_receipts WHERE request=?1",
            [&save.request],
            |row| {
                Ok(View {
                    game: row.get(0)?,
                    ply: row.get(1)?,
                    revision: row.get(2)?,
                    text: row.get(3)?,
                })
            },
        )
        .optional()?;
    if let Some(receipt) = &receipt {
        ensure!(
            receipt.game == key.game
                && receipt.ply == key.ply
                && receipt.revision == save.revision + 1
                && receipt.text == save.text,
            Error::Conflict
        );
    }
    Ok(receipt)
}

pub fn apply(db: &Transaction<'_>, key: Key, save: Save) -> Result<View> {
    let current: Option<i64> = db
        .query_row(
            "SELECT revision FROM position_notes WHERE game=?1 AND ply=?2",
            params![key.game, key.ply],
            |row| row.get(0),
        )
        .optional()?;
    ensure!(current.unwrap_or(0) == save.revision, Error::Conflict);
    let revision = save.revision + 1;
    db.execute(
        "INSERT INTO position_notes(game,ply,revision,text) VALUES(?1,?2,?3,?4)
         ON CONFLICT(game,ply) DO UPDATE SET revision=excluded.revision,text=excluded.text",
        params![key.game, key.ply, revision, save.text],
    )?;
    db.execute(
        "INSERT INTO position_note_receipts(request,game,ply,revision,text) VALUES(?1,?2,?3,?4,?5)",
        params![save.request, key.game, key.ply, revision, save.text],
    )?;
    Ok(View {
        game: key.game,
        ply: key.ply,
        revision,
        text: save.text,
    })
}
