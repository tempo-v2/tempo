//! Games' addressed count of archived, versioned learner departures.
use crate::{game_ir::Mainline, scanner::REPERTOIRE_V2};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{BTreeMap, BTreeSet};
// The archive's ply identifies a unique prefix length within a canonical game.
// Prefixes use canonical UCI and the four position-bearing FEN fields.
fn position_fields(fen: &str) -> &str {
    fen.rsplitn(3, ' ').last().unwrap_or(fen)
}

pub(crate) fn prefix_key(
    root: &str,
    moves: impl IntoIterator<Item = impl AsRef<str>>,
) -> blake3::Hasher {
    let mut hash = blake3::Hasher::new();
    hash.update(position_fields(root).as_bytes());
    for item in moves {
        hash.update(b" ");
        hash.update(item.as_ref().as_bytes());
    }
    hash
}

pub fn upgrade(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE drill_game_misses (
        repertoire TEXT NOT NULL, prefix BLOB NOT NULL, answer_version TEXT NOT NULL,
        games INTEGER NOT NULL CHECK(games > 0),
        PRIMARY KEY(repertoire,prefix,answer_version)
    ) STRICT, WITHOUT ROWID;",
    )?;
    // Offline migration under the installation lock. Stream one mismatch at a time.
    let mut stmt = db.prepare(
        "SELECT m.ply,m.repertoire_id,m.answer_version,g.game_ir
        FROM mismatches m JOIN games g ON g.id=m.game_id
        WHERE m.detector_version=?1 AND m.ply>0",
    )?;
    let mut rows = stmt.query([REPERTOIRE_V2])?;
    while let Some(row) = rows.next()? {
        record(
            db,
            row.get(0)?,
            row.get_ref(1)?.as_str()?,
            row.get_ref(2)?.as_str()?,
            row.get_ref(3)?.as_blob()?,
        )?;
    }
    Ok(())
}

pub type Prefixes = BTreeMap<usize, blake3::Hash>;

/// One indexed archive read and one traversal for all differing plies in a sealed batch.
/// The job reader calls this before submitting any transaction to the writer.
pub fn prefixes(
    db: &Connection,
    game: &str,
    version: i64,
    plies: impl IntoIterator<Item = usize>,
) -> Result<Prefixes> {
    if version != REPERTOIRE_V2 {
        return Ok(Prefixes::new());
    }
    let wanted: BTreeSet<_> = plies.into_iter().filter(|ply| *ply > 0).collect();
    let mut found = Prefixes::new();
    let Some(&end) = wanted.last() else {
        return Ok(found);
    };
    ensure!(
        end < crate::chess::MAX_PLIES,
        "Invalid archived mismatch ply"
    );
    let bytes: Vec<u8> = db.query_row(
        "SELECT game_ir FROM games WHERE id=?1 AND octet_length(game_ir)<=?2",
        params![game, Mainline::MAX_ENCODED_BYTES],
        |row| row.get(0),
    )?;
    let game = Mainline::decode(&bytes)?;
    let mut hash = prefix_key(game.start(), std::iter::empty::<&str>());
    for (ply, movement) in game.moves().enumerate().take(end + 1) {
        if wanted.contains(&ply) {
            found.insert(ply, hash.finalize());
        }
        hash.update(b" ").update(movement.as_bytes());
    }
    ensure!(
        found.len() == wanted.len(),
        "Archived mismatch lies beyond the game"
    );
    Ok(found)
}

pub fn apply(
    db: &Connection,
    ply: usize,
    repertoire: &str,
    version: &str,
    keys: &Prefixes,
) -> Result<()> {
    if ply == 0 {
        return Ok(());
    }
    increment(
        db,
        repertoire,
        version,
        keys.get(&ply).context("Missing prepared archive prefix")?,
    )
}

fn record(
    db: &Connection,
    ply: usize,
    repertoire: &str,
    version: &str,
    bytes: &[u8],
) -> Result<()> {
    let mainline = Mainline::decode(bytes)?;
    let mut moves = mainline.moves();
    let key = prefix_key(mainline.start(), moves.by_ref().take(ply)).finalize();
    ensure!(
        moves.next().is_some(),
        "Archived mismatch lies beyond the game"
    );
    increment(db, repertoire, version, &key)
}

fn increment(db: &Connection, repertoire: &str, version: &str, key: &blake3::Hash) -> Result<()> {
    db.prepare_cached(
        "INSERT INTO drill_game_misses VALUES(?1,?2,?3,1)
        ON CONFLICT(repertoire,prefix,answer_version) DO UPDATE SET games=games+1",
    )?
    .execute(params![repertoire, key.as_bytes(), version])?;
    Ok(())
}

pub(crate) fn count(
    db: &Connection,
    repertoire: &str,
    prefix: &blake3::Hasher,
    opponent: &str,
    answer_version: &str,
) -> Result<u64> {
    let key = prefix
        .clone()
        .update(b" ")
        .update(opponent.as_bytes())
        .finalize();
    Ok(db.prepare_cached("SELECT games FROM drill_game_misses WHERE repertoire=?1 AND prefix=?2 AND answer_version=?3")?
        .query_row(params![repertoire,key.as_bytes(),answer_version],|row|row.get(0)).optional()?.unwrap_or(0))
}

pub struct Mismatch<'a> {
    pub game: &'a str,
    pub ply: usize,
    pub position: &'a str,
    pub repertoire: &'a str,
    pub answer_version: &'a str,
    pub played: &'a str,
    pub detector_version: i64,
}

pub fn write_mismatch(db: &Connection, miss: Mismatch<'_>, prefixes: &Prefixes) -> Result<()> {
    let inserted = db.execute(
        "INSERT OR IGNORE INTO mismatches VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![
            miss.game,
            miss.ply,
            miss.position,
            miss.repertoire,
            miss.answer_version,
            miss.played,
            miss.detector_version
        ],
    )?;
    if inserted == 1 && miss.detector_version == REPERTOIRE_V2 {
        apply(db, miss.ply, miss.repertoire, miss.answer_version, prefixes)?;
    }
    Ok(())
}
