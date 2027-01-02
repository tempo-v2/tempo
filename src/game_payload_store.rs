use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};
use std::{
    io::{self, Read, Seek, SeekFrom},
    time::Instant,
};

pub(crate) const CHUNK: usize = 256 * 1024;
// Aggregate manual staging reservation from game_payload_admission.
// The browser delivers arbitrarily many windows under this reservation.
const MANUAL_CAPACITY: usize = 200_278_016;
pub(crate) const FILES: usize = 4;
const RECLAIM_CHUNKS: usize = 4;

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Pgn,
    Provider,
    Detector,
    Comparison,
}

impl Kind {
    pub(crate) const fn limit(self) -> usize {
        match self {
            Self::Pgn => MANUAL_CAPACITY,
            Self::Provider | Self::Detector => 32 * 1024 * 1024,
            Self::Comparison => 256 * 1024,
        }
    }

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Pgn => "pgn",
            Self::Provider => "provider",
            Self::Detector => "detector",
            Self::Comparison => "comparison",
        }
    }
}

#[derive(Debug)]
pub struct Unavailable;

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Games file staging is busy. Retry.")
    }
}

impl std::error::Error for Unavailable {}

/// Claim a fresh output slot in the same transaction that accepts the job.
pub(crate) fn admit_output(db: &Connection, job: i64, kind: &str) -> Result<bool> {
    let prior: Option<String> = db.query_row(
        "SELECT kind FROM game_output_lease WHERE job=?1",
        [job], |row| row.get(0),
    ).optional()?;
    if let Some(prior) = prior {
        ensure!(prior == kind, "Games job changes output role");
        return Ok(true);
    }
    if !output_available(db, kind)? {
        return Ok(false);
    }
    db.execute("INSERT INTO game_output_lease(job,kind) VALUES (?1,?2)", params![job,kind])?;
    Ok(true)
}

pub(crate) fn output_available(db: &Connection, kind: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM game_output_lease INDEXED BY game_output_fresh_slot
                           WHERE kind=?1 AND grandfathered=0 AND parked_detector IS NULL
                           LIMIT 1 OFFSET CASE ?1 WHEN 'comparison' THEN 3 ELSE 0 END)",
        [kind], |row| row.get(0),
    )?)
}

pub(crate) fn output_held(db: &Connection, job: i64) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_output_lease WHERE job=?1)",
        [job],
        |row| row.get(0),
    )?)
}

pub(crate) fn release_empty_output(
    tx: &Transaction<'_>,
    job: i64,
    failed: bool,
) -> Result<()> {
    tx.execute(
        "DELETE FROM game_output_lease WHERE job=?1
           AND NOT EXISTS (SELECT 1 FROM game_payload WHERE output_job=?1)
           AND (NOT ?2 OR (grandfathered=0 AND kind IN ('provider','comparison','detector')))",
        params![job, failed],
    )?;
    Ok(())
}

pub(crate) fn fresh_detector_owner(db: &Connection) -> Result<Option<i64>> {
    Ok(db.query_row(
        "SELECT job FROM game_output_lease INDEXED BY game_output_fresh_slot
         WHERE kind='detector' AND grandfathered=0 AND parked_detector IS NULL LIMIT 1",
        [],
        |row| row.get(0),
    ).optional()?)
}

pub(crate) fn detector_recovery_available(db: &Connection, detector: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT parked_files<6 AND NOT EXISTS(
            SELECT 1 FROM game_output_lease INDEXED BY game_output_parked_detector
            WHERE parked_detector=?1
         ) FROM game_payload_quota WHERE singleton=1",
        [detector],
        |row| row.get(0),
    )?)
}

/// Discard an uncommitted collection proposal after the runner has detached it.
pub(crate) fn retire_detector_proposal(tx: &Transaction<'_>, job: i64) -> Result<()> {
    tx.execute(
        "UPDATE game_payload SET state=2 WHERE output_job=?1 AND kind='detector' AND state=0",
        [job],
    )?;
    Ok(())
}

pub(crate) fn park_complete_detector_output(
    tx: &Transaction<'_>,
    job: i64,
    detector: &str,
) -> Result<()> {
    tx.execute(
        "UPDATE game_output_lease SET parked_detector=?2
         WHERE job=?1 AND kind='detector' AND grandfathered=0 AND parked_detector IS NULL
           AND EXISTS(SELECT 1 FROM game_payload WHERE output_job=?1
                      AND state IN (0,1) AND size=written AND size>0)",
        params![job,detector],
    )?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn output_parked(db: &Connection, job: i64) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_output_lease WHERE job=?1 AND parked_detector IS NOT NULL)",
        [job],
        |row| row.get(0),
    )?)
}

pub(crate) enum OutputProposal {
    Reclaiming,
    Complete { id: String, basis: String },
    Partial { id: String, basis: String, size: usize, written: usize },
}

/// Schema 82 copied frozen sidecars before downloads had a window digest.
/// Later windows on the same grandfathered lease still require their own basis.
pub(crate) fn verify_provider_payload(
    db: &Connection,
    job: i64,
    file: &str,
    basis: &str,
    offset: u64,
) -> Result<()> {
    let matches: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM jobs j JOIN game_payload p ON p.id=j.game_payload_id
            WHERE j.id=?1 AND p.id=?2 AND p.output_job=j.id
              AND p.kind='provider' AND p.state=1 AND p.written=p.size
              AND j.window_offset=?4 AND j.window_offset BETWEEN 0 AND p.size
              AND (p.output_basis=?3 OR (
                p.grandfathered=1 AND p.output_basis='predecessor' AND EXISTS(
                    SELECT 1 FROM game_payload_legacy_archive a
                    WHERE a.job=j.id AND a.bytes=p.size
                )
              ))
        )",
        params![job, file, basis, offset], |r| r.get(0),
    )?;
    ensure!(matches, "staged provider payload does not match the saved window");
    Ok(())
}

pub(crate) fn output_basis(db: &Connection, job: i64) -> Result<Option<String>> {
    Ok(db.query_row(
        "SELECT output_basis FROM game_payload WHERE output_job=?1 AND state=0",
        [job], |row| row.get(0),
    ).optional()?)
}

pub(crate) fn recover_output(
    db: &Connection,
    job: i64,
    kind: Kind,
) -> Result<Option<OutputProposal>> {
    ensure!(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_output_lease WHERE job=?1 AND kind=?2)",
        params![job,kind.name()], |row| row.get::<_, bool>(0),
    )?, "Games job has no output lease");
    let saved: Option<(String, String, usize, usize, i64)> = db.query_row(
        "SELECT id,output_basis,size,written,state FROM game_payload WHERE output_job=?1",
        [job],
        |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?)),
    ).optional()?;
    Ok(match saved {
        None => None,
        Some((_, _, _, _, 2)) => Some(OutputProposal::Reclaiming),
        Some((id, basis, size, written, 0)) if size == written => Some(OutputProposal::Complete { id, basis }),
        Some((id, basis, size, written, 0)) => Some(OutputProposal::Partial { id, basis, size, written }),
        Some(_) => anyhow::bail!("Games output is attached without its checkpoint"),
    })
}

pub(crate) fn reserve_output(db: &Connection, job: i64, id: &str, basis: &str, kind: Kind, size: usize) -> Result<()> {
    ensure!(size <= kind.limit(), "Games payload exceeds its byte limit");
    let grandfathered: bool = db.query_row(
        "SELECT grandfathered FROM game_output_lease WHERE job=?1 AND kind=?2",
        params![job,kind.name()], |row| row.get(0),
    )?;
    ensure!(db.execute(
        "INSERT INTO game_payload(id,kind,size,output_job,grandfathered,output_basis)
         VALUES (?1,?2,?3,?4,?5,?6) ON CONFLICT(output_job) DO NOTHING",
        params![id,kind.name(),size,job,grandfathered,basis],
    )? == 1, Unavailable);
    Ok(())
}

pub(crate) fn retire_output(db: &Connection, job: i64, id: &str) -> Result<()> {
    ensure!(db.execute(
        "UPDATE game_payload SET state=2 WHERE output_job=?1 AND id=?2 AND state=0",
        params![job,id],
    )? == 1, "Games proposal changed before retirement");
    Ok(())
}

pub(crate) fn reserve(
    db: &Connection,
    id: &str,
    kind: Kind,
    size: usize,
    reap_after: i64,
) -> Result<usize> {
    let existing: Option<(String, usize, usize, i64)> = db
        .query_row(
            "SELECT kind,size,written,state FROM game_payload WHERE id=?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    if let Some((saved_kind, saved_size, written, state)) = existing {
        ensure!(state == 0, Unavailable);
        ensure!(
            saved_kind == kind.name() && saved_size == size,
            "Games payload reservation changed"
        );
        db.execute(
            "UPDATE game_payload SET reap_after=?2 WHERE id=?1",
            params![id, reap_after],
        )?;
        return Ok(written);
    }
    insert(db, id, kind, size, reap_after, false).map_err(|error| {
        match error.downcast_ref::<rusqlite::Error>() {
            Some(rusqlite::Error::SqliteFailure(_, Some(message)))
                if message == "Games payload capacity exhausted" =>
            {
                Unavailable.into()
            }
            _ => error,
        }
    })?;
    Ok(0)
}

/// Stopped migration preserves accepted predecessor payloads even over quota.
pub(crate) fn create_legacy(db: &Connection, id: &str, kind: Kind, size: usize) -> Result<()> {
    insert(db, id, kind, size, 0, true)
}

fn insert(
    db: &Connection,
    id: &str,
    kind: Kind,
    size: usize,
    reap_after: i64,
    grandfathered: bool,
) -> Result<()> {
    ensure!(size <= kind.limit(), "Games payload exceeds its byte limit");
    db.execute(
        "INSERT INTO game_payload(id,kind,size,reap_after,grandfathered) VALUES (?1,?2,?3,?4,?5)",
        params![id, kind.name(), size, reap_after, grandfathered],
    )?;
    Ok(())
}

pub(crate) fn size_output_reservation(db: &Connection, id: &str, size: usize) -> Result<()> {
    ensure!(
        db.execute(
            "UPDATE game_payload SET size=?2
             WHERE id=?1 AND kind<>'pgn' AND state=0 AND written=0 AND size>=?2",
            params![id, size],
        )? == 1,
        "Games reservation changed before its bytes were staged"
    );
    Ok(())
}

pub(crate) fn append(db: &mut Connection, id: &str, offset: usize, bytes: &[u8]) -> Result<()> {
    let tx = db.transaction()?;
    append_in(&tx, id, offset, bytes)?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn append_in(tx: &Transaction<'_>, id: &str, offset: usize, bytes: &[u8]) -> Result<()> {
    ensure!(offset.is_multiple_of(CHUNK) && !bytes.is_empty() && bytes.len() <= CHUNK);
    let digest: [u8; 32] = Sha256::digest(bytes).into();
    ensure!(
        tx.execute(
            "UPDATE game_payload SET written=written+?3
             WHERE id=?1 AND state=0 AND written=?2 AND ?3=min(?4,size-written)",
            params![id, offset, bytes.len(), CHUNK],
        )? == 1,
        "Games payload append did not match its reservation"
    );
    tx.execute(
        "INSERT INTO game_payload_chunk(payload,ordinal,bytes,sha256) VALUES (?1,?2,?3,?4)",
        params![id, offset / CHUNK, bytes, &digest[..]],
    )?;
    Ok(())
}

pub(crate) enum Reclaim {
    Idle,
    Progress { removed_output: Option<i64> },
}

pub(crate) fn reclaim(tx: &Transaction<'_>, live: &[String], now: i64) -> Result<Reclaim> {
    ensure!(live.len() <= FILES);
    let retired: Option<(i64, String)> = tx
        .query_row(
            "SELECT rowid,id FROM game_payload INDEXED BY game_payload_reclaim
         WHERE state <> 1 AND state=2 ORDER BY rowid LIMIT 1",
            [],
            |row| Ok((row.get(0)?,row.get(1)?)),
        )
        .optional()?;
    let expired: Option<(i64, String)> = tx
        .query_row(
            "SELECT rowid,id FROM game_payload INDEXED BY game_payload_expiry
             WHERE state=0 AND output_job IS NULL AND reap_after<=?1 AND id NOT IN (?2,?3,?4,?5)
             ORDER BY reap_after,id LIMIT 1",
            params![
                now,
                live.first().map(String::as_str).unwrap_or_default(),
                live.get(1).map(String::as_str).unwrap_or_default(),
                live.get(2).map(String::as_str).unwrap_or_default(),
                live.get(3).map(String::as_str).unwrap_or_default(),
            ],
            |row| Ok((row.get(0)?,row.get(1)?)),
        )
        .optional()?;
    // An abandoned manual upload and detached worker outputs share the same
    // reclamation bound. Later worker arrivals cannot starve an older upload.
    let id = retired.into_iter().chain(expired).min_by_key(|(age, _)| *age).map(|(_, id)| id);
    let Some(id) = id else { return Ok(Reclaim::Idle) };
    // Once reclamation starts a later delivery must allocate a fresh payload.
    tx.execute(
        "UPDATE game_payload SET state=2 WHERE id=?1 AND state=0",
        [&id],
    )?;
    tx.execute(
        "DELETE FROM game_payload_chunk WHERE payload=?1 AND ordinal IN
          (SELECT ordinal FROM game_payload_chunk WHERE payload=?1 ORDER BY ordinal LIMIT ?2)",
        params![id, RECLAIM_CHUNKS],
    )?;
    let removed_output = tx
        .query_row(
            "DELETE FROM game_payload WHERE id=?1 AND NOT EXISTS
               (SELECT 1 FROM game_payload_chunk WHERE payload=?1) RETURNING output_job",
            [&id],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()?
        .flatten();
    Ok(Reclaim::Progress { removed_output })
}

pub(crate) fn pending(db: &Connection, id: &str, kind: Kind, size: usize) -> Result<Option<usize>> {
    let row: Option<(String, usize, usize, i64)> = db
        .query_row(
            "SELECT kind,size,written,state FROM game_payload WHERE id=?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((saved_kind, saved_size, written, state)) = row else {
        return Ok(None);
    };
    ensure!(
        state == 0 && kind.name() == saved_kind && size == saved_size,
        "retained Games payload migration identity changed"
    );
    Ok(Some(written))
}

pub(crate) fn read_chunk(db: &Connection, id: &str, ordinal: usize) -> io::Result<Vec<u8>> {
    let (bytes, digest): (Vec<u8>, Vec<u8>) = db
        .query_row(
            "SELECT bytes,sha256 FROM game_payload_chunk WHERE payload=?1 AND ordinal=?2",
            params![id, ordinal],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(read_error)?;
    if bytes.is_empty() || bytes.len() > CHUNK || digest.as_slice() != &Sha256::digest(&bytes)[..] {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Games payload chunk digest does not match its bytes",
        ));
    }
    Ok(bytes)
}

pub(crate) fn verify_chunk_end(db: &Connection, id: &str, size: usize) -> Result<()> {
    let extra: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_payload_chunk
         WHERE payload=?1 AND ordinal>=?2)",
        params![id, size.div_ceil(CHUNK)],
        |row| row.get(0),
    )?;
    ensure!(!extra, "retained Games payload has a chunk beyond the source length");
    Ok(())
}

pub(crate) struct Input<'a> {
    db: &'a Connection,
    id: &'a str,
    size: u64,
    offset: u64,
    chunk: Option<(usize, Vec<u8>)>,
    deadline: Instant,
}

pub(crate) fn open<'a>(db: &'a Connection, id: &'a str, deadline: Instant) -> Result<Input<'a>> {
    check_deadline(deadline)?;
    let size = db
        .query_row(
            "SELECT size FROM game_payload WHERE id=?1 AND state=1 AND size=written",
            [id],
            |row| row.get(0),
        )
        .map_err(read_error)?;
    Ok(Input {
        db,
        id,
        size,
        offset: 0,
        chunk: None,
        deadline,
    })
}

fn check_deadline(deadline: Instant) -> io::Result<()> {
    if Instant::now() >= deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Games turn timed out.",
        ));
    }
    Ok(())
}

fn read_error(error: rusqlite::Error) -> io::Error {
    let kind = match error {
        rusqlite::Error::QueryReturnedNoRows => io::ErrorKind::NotFound,
        other
            if matches!(
                other.sqlite_error_code(),
                Some(
                    rusqlite::ErrorCode::DatabaseBusy
                        | rusqlite::ErrorCode::DatabaseLocked
                        | rusqlite::ErrorCode::OperationInterrupted
                )
            ) =>
        {
            return io::Error::new(io::ErrorKind::TimedOut, other);
        }
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, error)
}

impl Read for Input<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        check_deadline(self.deadline)?;
        if self.offset >= self.size || out.is_empty() {
            return Ok(0);
        }
        let absolute = self.offset as usize;
        let ordinal = absolute / CHUNK;
        let offset = absolute % CHUNK;
        if self
            .chunk
            .as_ref()
            .is_none_or(|(cached, _)| *cached != ordinal)
        {
            let bytes = read_chunk(self.db, self.id, ordinal)?;
            let expected = CHUNK.min(self.size as usize - ordinal * CHUNK);
            if bytes.len() != expected {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Games payload chunk has changed",
                ));
            }
            self.chunk = Some((ordinal, bytes));
        }
        let (_, bytes) = self.chunk.as_ref().expect("addressed chunk was loaded");
        let count = out.len().min(bytes.len() - offset);
        out[..count].copy_from_slice(&bytes[offset..offset + count]);
        self.offset += count as u64;
        check_deadline(self.deadline)?;
        Ok(count)
    }
}

impl Seek for Input<'_> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        check_deadline(self.deadline)?;
        self.offset = match position {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(relative) => self.size.checked_add_signed(relative),
            SeekFrom::Current(relative) => self.offset.checked_add_signed(relative),
        }
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid Games payload offset")
        })?;
        Ok(self.offset)
    }
}

#[cfg(test)]
pub(crate) fn stage_fixture(db: &mut Connection, id: &str, kind: Kind, bytes: &[u8]) -> Result<()> {
    create_legacy(db, id, kind, bytes.len())?;
    for (ordinal, chunk) in bytes.chunks(CHUNK).enumerate() {
        append(db, id, ordinal * CHUNK, chunk)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::Database, uploads::reclaim_payload};
    use std::time::Duration;

    #[test]
    fn sealed_reader_rejects_same_length_change_before_copying_bytes() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = Database::init(&directory.path().join("integrity.sqlite3"))?;
        let original = b"1. e4 *";
        reserve(&db, "checked", Kind::Pgn, original.len(), 0)?;
        append(&mut db, "checked", 0, original)?;
        db.execute(
            "INSERT INTO jobs(provider,username,operation,status,game_payload_id)
             VALUES ('pgn','Learner','upload','queued','checked')",
            [],
        )?;
        let digest: Vec<u8> = db.query_row(
            "SELECT sha256 FROM game_payload_chunk WHERE payload='checked' AND ordinal=0",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(digest.as_slice(), &Sha256::digest(original)[..]);
        db.execute(
            "UPDATE game_payload_chunk SET bytes=?1 WHERE payload='checked' AND ordinal=0",
            [&b"1. d4 *"[..]],
        )?;
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut input = open(&db, "checked", deadline)?;
        let mut buffer = [b'?'; 7];
        assert_eq!(input.read(&mut buffer).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(&buffer, b"???????");
        drop(input);

        db.execute(
            "UPDATE game_payload_chunk SET bytes=?1 WHERE payload='checked' AND ordinal=0",
            [&original[..]],
        )?;
        open(&db, "checked", deadline)?.read_exact(&mut buffer)?;
        assert_eq!(&buffer, original);
        Ok(())
    }

    #[test]
    fn incomplete_append_never_attaches_and_reclaim_is_addressed() -> Result<()> {
        let device = tempfile::tempdir()?;
        let mut db = Database::init(&device.path().join("fixture.sqlite3"))?;
        let size = CHUNK * 4 + 3;
        reserve(&db, "live", Kind::Pgn, size, 0)?;
        append(&mut db, "live", 0, &vec![b'a'; CHUNK])?;
        assert!(append(&mut db, "live", 0, &vec![b'x'; CHUNK]).is_err());
        let attach = "INSERT INTO jobs(provider,username,operation,status,game_payload_id)
                      VALUES ('pgn','Learner','upload','queued','live')";
        assert!(db.execute(attach, []).is_err());
        for (ordinal, byte) in [b'b', b'c', b'd'].into_iter().enumerate() {
            append(&mut db, "live", CHUNK * (ordinal + 1), &vec![byte; CHUNK])?;
        }
        append(&mut db, "live", CHUNK * 4, b"end")?;
        db.execute(attach, [])?;
        assert!(!reclaim_payload(&mut db, &[], 0)?);
        let mut input = open(&db, "live", Instant::now() + Duration::from_secs(1))?;
        input.seek(SeekFrom::Start(CHUNK as u64 - 2))?;
        let mut boundary = [0; 5];
        input.read_exact(&mut boundary)?;
        assert_eq!(&boundary, b"aabbb");
        drop(input);
        let failed = db.transaction()?;
        failed.execute(
            "UPDATE jobs SET game_payload_id=NULL WHERE game_payload_id='live'",
            [],
        )?;
        failed.rollback()?;
        assert!(!reclaim_payload(&mut db, &[], 0)?);
        db.execute(
            "UPDATE jobs SET game_payload_id=NULL WHERE game_payload_id='live'",
            [],
        )?;
        assert!(reclaim_payload(&mut db, &[], 0)?);
        assert_eq!(
            db.query_row("SELECT count(*) FROM game_payload_chunk", [], |row| row
                .get::<_, u32>(0))?,
            1
        );
        assert!(reclaim_payload(&mut db, &[], 0)?);
        assert!(!reclaim_payload(&mut db, &[], 0)?);
        let active = "held".to_owned();
        reserve(&db, &active, Kind::Pgn, 1, 0)?;
        assert!(!reclaim_payload(&mut db, &[active], 0)?);
        assert!(reclaim_payload(&mut db, &[], 0)?);
        Ok(())
    }
}
