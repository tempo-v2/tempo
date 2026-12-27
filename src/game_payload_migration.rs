//! Stopped schema-82 conversion. The serving process never opens legacy sidecars.
use crate::game_payload_store::{self, CHUNK, Kind};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use rustix::fs::{Mode, OFlags, open, openat};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Cursor, Read, Seek},
    path::Path,
};

pub(crate) fn ready(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT ready FROM game_payload_migration WHERE singleton=1",
        [],
        |row| row.get(0),
    )?)
}

pub(crate) fn complete(db: &mut Connection, path: &Path, active_schema: i32) -> Result<()> {
    if ready(db)? {
        return Ok(());
    }
    // Enrollment is finite and fenced by the stopped predecessor migration.
    // Include jobs with no current spool so they can resume future windows.
    db.execute(
        "INSERT INTO game_output_lease(job,kind,grandfathered)
         SELECT id,CASE
           WHEN provider IN ('lichess','chesscom') THEN 'provider'
           WHEN operation='compare_game' THEN 'comparison'
           WHEN operation IN ('compare_all','compare_new') AND upload_file IS NULL AND payload IS NULL THEN 'feeder'
           ELSE 'detector' END,1
         FROM jobs
         WHERE (status<>'done' OR upload_file IS NOT NULL OR payload IS NOT NULL)
           AND ((provider IN ('lichess','chesscom') AND operation IN ('all','new'))
             OR (provider='archive' AND operation IN (
               'compare_game','compare_all','compare_new','capture_all','capture_new',
               'fork_all','fork_new','mate_all','mate_new','mate_audit','mate_backfill'
             )))
         ON CONFLICT(job) DO NOTHING",
        [],
    )?;
    while let Some(job) = next(db)? {
        let id = job.id;
        copy(db, path, job)
            .with_context(|| format!("Could not preserve accepted Games payload for job {id}"))?;
    }
    let tx = db.transaction()?;
    let leftover = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM jobs WHERE upload_file IS NOT NULL OR payload IS NOT NULL)",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    ensure!(
        !leftover,
        "Games payload migration did not account for all predecessor inputs"
    );
    verify_copied(&tx)?;
    tx.execute(
        "UPDATE game_payload_migration SET ready=1 WHERE singleton=1 AND ready=0",
        [],
    )?;
    tx.pragma_update(None, "user_version", active_schema)?;
    tx.commit()?;
    Ok(())
}

fn verify_copied(db: &Connection) -> Result<()> {
    let mut first = i64::MIN;
    loop {
        let next: Option<(i64, usize, String)> = db.query_row(
            "SELECT job,bytes,digest FROM game_payload_legacy_archive
             WHERE job>=?1 ORDER BY job LIMIT 1",
            [first],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional()?;
        let Some((job, size, digest)) = next else { return Ok(()) };
        verify_copied_payload(db, job, size, &digest)
            .with_context(|| format!("Could not verify migrated Games payload for job {job}"))?;
        let Some(next) = job.checked_add(1) else { return Ok(()) };
        first = next;
    }
}

fn verify_copied_payload(db: &Connection, job: i64, size: usize, expected: &str) -> Result<()> {
    let id = format!("legacy-{job}");
    let attached: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM jobs JOIN game_payload ON game_payload.id=jobs.game_payload_id
            WHERE jobs.id=?1 AND game_payload.id=?2 AND game_payload.state=1
              AND game_payload.size=?3 AND game_payload.written=?3
         )",
        params![job, id, size],
        |row| row.get(0),
    )?;
    ensure!(attached, "migrated Games payload attachment changed");
    game_payload_store::verify_chunk_end(db, &id, size)?;
    let mut digest = Sha256::new();
    for offset in (0..size).step_by(CHUNK) {
        let bytes = game_payload_store::read_chunk(db, &id, offset / CHUNK)?;
        ensure!(bytes.len() == CHUNK.min(size - offset), "migrated Games payload chunk length changed");
        digest.update(bytes);
    }
    ensure!(format!("{:x}", digest.finalize()) == expected, "migrated Games payload differs from its archived digest");
    Ok(())
}

struct Legacy {
    id: i64,
    kind: Kind,
    file: Option<String>,
    inline_size: Option<usize>,
}

fn next(db: &Connection) -> Result<Option<Legacy>> {
    let last: Option<i64> = db.query_row(
        "SELECT last_job FROM game_payload_migration WHERE singleton=1",
        [],
        |row| row.get(0),
    )?;
    let first = match last {
        None => i64::MIN,
        Some(id) => match id.checked_add(1) {
            Some(next) => next,
            None => return Ok(None),
        },
    };
    let row = db
        .query_row(
            "SELECT id,provider,operation,upload_file,length(CAST(payload AS BLOB)) FROM jobs
         WHERE id>=?1 AND (upload_file IS NOT NULL OR payload IS NOT NULL) ORDER BY id LIMIT 1",
            [first],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<usize>>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((id, provider, operation, file, inline_size)) = row else {
        return Ok(None);
    };
    let kind = match (provider.as_str(), operation.as_str()) {
        ("pgn", "upload") => Kind::Pgn,
        ("lichess" | "chesscom", "new" | "all") => Kind::Provider,
        ("archive", "compare_game") => Kind::Comparison,
        ("archive", operation) if crate::job_store::scan_detector(operation).is_some() => {
            Kind::Detector
        }
        _ => anyhow::bail!("unsupported retained Games payload owner for job {id}"),
    };
    ensure!(
        file.is_none() || inline_size.is_none(),
        "conflicting retained payload sources for job {id}"
    );
    ensure!(
        inline_size.is_none() || matches!(kind, Kind::Pgn),
        "unsupported inline payload for job {id}"
    );
    Ok(Some(Legacy {
        id,
        kind,
        file,
        inline_size,
    }))
}

trait Source: Read + Seek {}
impl<T: Read + Seek> Source for T {}

fn copy(db: &mut Connection, path: &Path, job: Legacy) -> Result<()> {
    let (mut input, size, source): (Box<dyn Source>, usize, &str) =
        match (job.file.as_deref(), job.inline_size) {
            (Some(name), None) => {
                ensure!(
                    name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit()),
                    "invalid sidecar identity"
                );
                let dir = open(
                    path.with_extension("uploads"),
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )?;
                let fd = openat(
                    dir,
                    name,
                    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                )?;
                let file = File::from(fd);
                let metadata = file.metadata()?;
                ensure!(
                    metadata.is_file(),
                    "retained Games sidecar is not a regular file"
                );
                (Box::new(file), usize::try_from(metadata.len())?, name)
            }
            (None, Some(size)) => {
                ensure!(
                    size <= job.kind.limit(),
                    "retained inline payload exceeds its historical cap"
                );
                let bytes: Vec<u8> = db.query_row(
                    "SELECT CAST(payload AS BLOB) FROM jobs WHERE id=?1",
                    [job.id],
                    |row| row.get(0),
                )?;
                ensure!(
                    bytes.len() == size,
                    "retained inline payload length changed"
                );
                (Box::new(Cursor::new(bytes)), size, "inline")
            }
            _ => anyhow::bail!("retained Games payload source is missing"),
        };
    ensure!(
        size <= job.kind.limit(),
        "retained Games payload exceeds its historical cap"
    );
    let digest = source_digest(&mut input, size)?;
    input.rewind()?;
    db.execute(
        "INSERT INTO game_payload_legacy_archive(job,source,bytes,digest) VALUES (?1,?2,?3,?4)
         ON CONFLICT(job) DO NOTHING",
        params![job.id, source, size, digest],
    )?;
    let original = db.query_row(
        "SELECT source,bytes,digest FROM game_payload_legacy_archive WHERE job=?1",
        [job.id],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, usize>(1)?,
                row.get::<_, String>(2)?,
            ))
        },
    )?;
    ensure!(
        original == (source.to_owned(), size, digest.clone()),
        "retained Games source changed after migration began"
    );
    let identity = format!("legacy-{}", job.id);
    let written = match game_payload_store::pending(db, &identity, job.kind, size)? {
        Some(written) => written,
        None => {
            if matches!(job.kind, Kind::Pgn) {
                game_payload_store::create_legacy(db, &identity, job.kind, size)?;
            } else {
                game_payload_store::reserve_output(db, job.id, &identity, "predecessor", job.kind, size)?;
            }
            0
        }
    };
    ensure!(
        copy_verified(db, &identity, size, written, input)? == digest,
        "verified Games payload differs from the original source"
    );
    let tx = db.transaction()?;
    ensure!(
        tx.execute(
            "UPDATE jobs SET game_payload_id=?2,upload_file=NULL,payload=NULL
             WHERE id=?1 AND game_payload_id IS NULL AND upload_file IS ?3 AND (payload IS NOT NULL)=?4",
            params![job.id, identity, job.file, job.inline_size.is_some()],
        )? == 1,
        "retained Games job changed during exclusive migration"
    );
    tx.execute(
        "UPDATE game_payload_migration SET last_job=?1 WHERE singleton=1 AND ready=0",
        [job.id],
    )?;
    tx.commit()?;
    Ok(())
}

fn source_digest(mut input: impl Read, size: usize) -> Result<String> {
    let mut source = Sha256::new();
    let mut buffer = vec![0; CHUNK];
    for offset in (0..size).step_by(CHUNK) {
        let bytes = &mut buffer[..CHUNK.min(size - offset)];
        input.read_exact(bytes)?;
        source.update(&*bytes);
    }
    ensure!(
        input.read(&mut [0])? == 0,
        "retained Games source grew during migration"
    );
    Ok(format!("{:x}", source.finalize()))
}

fn copy_verified(
    db: &mut Connection,
    identity: &str,
    size: usize,
    written: usize,
    mut input: impl Read,
) -> Result<String> {
    game_payload_store::verify_chunk_end(db, identity, size)?;
    let mut source = Sha256::new();
    let mut stored = Sha256::new();
    let mut buffer = vec![0; CHUNK];
    for offset in (0..size).step_by(CHUNK) {
        let count = CHUNK.min(size - offset);
        let bytes = &mut buffer[..count];
        input.read_exact(bytes)?;
        source.update(&*bytes);
        if offset >= written {
            game_payload_store::append(db, identity, offset, bytes)?;
        }
        let persisted = game_payload_store::read_chunk(db, identity, offset / CHUNK)?;
        ensure!(
            persisted == bytes,
            "retained Games payload copy differs from its source"
        );
        stored.update(&persisted);
    }
    ensure!(
        input.read(&mut [0])? == 0,
        "retained Games payload grew during migration"
    );
    let digest = source.finalize();
    ensure!(
        digest == stored.finalize(),
        "retained Games payload digest differs"
    );
    Ok(format!("{digest:x}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::Database, game_payload_store::CHUNK};
    use std::fs;

    #[test]
    fn missing_predecessor_sidecar_fences_schema_until_resumed() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("backup.sqlite3");
        let db = Database::predecessor(&path, 77)?;
        db.execute_batch(
            "INSERT INTO jobs(id,provider,username,operation,status,payload,cursor)
             VALUES (41,'pgn','Learner','upload','running','1. e4 *','5');
             INSERT INTO jobs(id,provider,username,operation,status,upload_file,window_offset)
             VALUES (42,'pgn','Learner','upload','failed','aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',4);",
        )?;
        drop(db);
        let lost = Database::migrate_empty_or_current(&path).unwrap_err();
        assert!(lost.to_string().contains("job 42"));
        assert!(
            Database::init(&path)
                .unwrap_err()
                .to_string()
                .contains("incomplete")
        );
        assert!(
            Database::open(&path)
                .unwrap_err()
                .to_string()
                .contains("incomplete")
        );
        assert!(
            Database::read(&path)
                .unwrap_err()
                .to_string()
                .contains("incomplete")
        );
        let observed = Connection::open(&path)?;
        assert_eq!(Database::version(&observed)?, 83);
        assert!(!ready(&observed)?);
        assert_eq!(
            game_payload_store::read_chunk(&observed, "legacy-41", 0)?,
            b"1. e4 *"
        );
        let legacy_source: String =
            observed.query_row("SELECT upload_file FROM jobs WHERE id=42", [], |row| {
                row.get(0)
            })?;
        drop(observed);
        let uploads = path.with_extension("uploads");
        fs::create_dir(&uploads)?;
        let sidecar = uploads.join(legacy_source);
        let mut bytes = vec![b' '; CHUNK + 3];
        bytes[CHUNK..].copy_from_slice(b"e4*");
        fs::write(&sidecar, &bytes)?;
        let digest = format!("{:x}", Sha256::digest(&bytes));
        let mut interrupted = Connection::open(&path)?;
        interrupted.execute(
            "INSERT INTO game_payload_legacy_archive(job,source,bytes,digest) VALUES (42,?1,?2,?3)",
            params![
                sidecar.file_name().unwrap().to_str().unwrap(),
                bytes.len(),
                digest
            ],
        )?;
        game_payload_store::create_legacy(&interrupted, "legacy-42", Kind::Pgn, bytes.len())?;
        game_payload_store::append(&mut interrupted, "legacy-42", 0, &vec![b'x'; CHUNK])?;
        drop(interrupted);

        let mut altered = bytes.clone();
        altered[CHUNK] = b'x';
        fs::write(&sidecar, &altered)?;
        let changed = Database::migrate_empty_or_current(&path).unwrap_err();
        assert!(format!("{changed:#}").contains("source changed after migration began"));
        assert_eq!(fs::read(&sidecar)?, altered);
        fs::write(&sidecar, &bytes)?;
        let corrupted = Database::migrate_empty_or_current(&path).unwrap_err();
        assert!(format!("{corrupted:#}").contains("copy differs from its source"));
        assert!(Database::init(&path).is_err());

        let repair_fixture = Connection::open(&path)?;
        repair_fixture.execute(
            "UPDATE game_payload_chunk SET bytes=?1 WHERE payload='legacy-42' AND ordinal=0",
            [&bytes[..CHUNK]],
        )?;
        drop(repair_fixture);
        let mismatched_digest = Database::migrate_empty_or_current(&path).unwrap_err();
        assert!(format!("{mismatched_digest:#}").contains("chunk digest does not match"));
        assert!(Database::init(&path).is_err());

        let repair_fixture = Connection::open(&path)?;
        let prefix_digest: [u8; 32] = Sha256::digest(&bytes[..CHUNK]).into();
        repair_fixture.execute(
            "UPDATE game_payload_chunk SET sha256=?1 WHERE payload='legacy-42' AND ordinal=0",
            [&prefix_digest[..]],
        )?;
        // Leave a gap after the expected chunk range. A point lookup at the
        // first invalid ordinal would miss this fully checksummed extra row.
        let extra = b"unexpected chunk";
        let extra_digest: [u8; 32] = Sha256::digest(extra).into();
        repair_fixture.execute(
            "INSERT INTO game_payload_chunk(payload,ordinal,bytes,sha256)
             VALUES ('legacy-42',3,?1,?2)",
            params![&extra[..], &extra_digest[..]],
        )?;
        drop(repair_fixture);
        let extra_chunk = Database::migrate_empty_or_current(&path).unwrap_err();
        assert!(format!("{extra_chunk:#}").contains("chunk beyond the source length"));
        assert!(Database::init(&path).is_err());
        let fenced = Connection::open(&path)?;
        assert_eq!(Database::version(&fenced)?, 83);
        assert!(!ready(&fenced)?);
        assert_eq!(fs::read(&sidecar)?, bytes);
        assert_eq!(
            game_payload_store::read_chunk(&fenced, "legacy-42", 3)?,
            extra
        );
        assert!(game_payload_store::read_chunk(&fenced, "legacy-42", 1).is_err());
        assert_eq!(fenced.execute(
            "DELETE FROM game_payload_chunk WHERE payload='legacy-42' AND ordinal=3",
            [],
        )?, 1);
        fenced.execute(
            "INSERT INTO game_payload_chunk(payload,ordinal,bytes,sha256)
             VALUES ('legacy-41',3,?1,?2)",
            params![&extra[..], &extra_digest[..]],
        )?;
        drop(fenced);
        // Job 41 was completed before the first stop. The resumed copy loop
        // never visits it again, so only the final fence can catch this row.
        for _ in 0..2 {
            let prior_copy = Database::migrate_empty_or_current(&path).unwrap_err();
            let error = format!("{prior_copy:#}");
            assert!(error.contains("migrated Games payload for job 41"));
            assert!(error.contains("chunk beyond the source length"));
            assert!(Database::init(&path).is_err());
        }
        let fenced = Connection::open(&path)?;
        assert_eq!(Database::version(&fenced)?, 83);
        assert!(!ready(&fenced)?);
        assert_eq!(game_payload_store::read_chunk(&fenced, "legacy-41", 3)?, extra);
        fenced.execute(
            "DELETE FROM game_payload_chunk WHERE payload='legacy-41' AND ordinal=3",
            [],
        )?;
        let altered = b"1. d4 *";
        let altered_digest: [u8; 32] = Sha256::digest(altered).into();
        fenced.execute(
            "UPDATE game_payload_chunk SET bytes=?1,sha256=?2 WHERE payload='legacy-41' AND ordinal=0",
            params![&altered[..], &altered_digest[..]],
        )?;
        drop(fenced);
        let prior_copy = Database::migrate_empty_or_current(&path).unwrap_err();
        assert!(format!("{prior_copy:#}").contains("migrated Games payload differs from its archived digest"));
        let fenced = Connection::open(&path)?;
        let original = b"1. e4 *";
        let original_digest: [u8; 32] = Sha256::digest(original).into();
        fenced.execute(
            "UPDATE game_payload_chunk SET bytes=?1,sha256=?2 WHERE payload='legacy-41' AND ordinal=0",
            params![&original[..], &original_digest[..]],
        )?;
        drop(fenced);
        Database::migrate_empty_or_current(&path)?;
        Database::migrate_empty_or_current(&path)?;
        let db = Database::init(&path)?;
        assert!(ready(&db)?);
        assert_eq!(fs::read(sidecar)?, bytes);
        assert_eq!(
            game_payload_store::read_chunk(&db, "legacy-42", 0)?,
            bytes[..CHUNK]
        );
        assert_eq!(
            game_payload_store::read_chunk(&db, "legacy-42", 1)?,
            bytes[CHUNK..]
        );
        assert_eq!(
            db.query_row(
                "SELECT status,window_offset,game_payload_id,upload_file FROM jobs WHERE id=42",
                [],
                |row| Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?
                )),
            )?,
            ("failed".into(), 4, "legacy-42".into(), None)
        );
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM game_payload_legacy_archive",
                [],
                |row| row.get::<_, i64>(0)
            )?,
            2
        );
        Ok(())
    }

    #[test]
    fn legacy_provider_without_spool_keeps_exact_capacity_across_windows() -> Result<()> {
        use crate::job_store::{self, Admission, NewJob, StartJob};
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("legacy-provider.sqlite3");
        let db = Database::predecessor(&path, 81)?;
        db.execute(
            "INSERT INTO jobs(id,provider,username,operation,status,cursor)
             VALUES (21,'lichess','Learner','all','queued','legacy-window')",
            [],
        )?;
        drop(db);
        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        job_store::save_settings(&mut db, [("chesscom".into(), "Learner".into())].into())?;
        let fresh = job_store::start(
            &mut db,
            NewJob::Command(StartJob { provider: "chesscom".into(), operation: "new".into() }),
            &Admission::Enabled,
        )?;
        let old = job_store::next(&mut db, None, true)?.unwrap();
        assert_eq!(old.id, 21);
        let cursor: String = db.query_row("SELECT cursor FROM jobs WHERE id=21", [], |row| row.get(0))?;
        assert_eq!(cursor, "legacy-window");
        assert!(!game_payload_store::output_available(&db, "provider")?);
        game_payload_store::reserve_output(&db, 21, "legacy-first", "first", Kind::Provider, 1)?;
        game_payload_store::append(&mut db, "legacy-first", 0, b"1")?;
        let expected = job_store::provider_cursor(&db, 21)?;
        job_store::checkpoint_provider_window(&mut db, &expected, "legacy-window", Some("legacy-first"), 0)?;
        assert_eq!(job_store::next(&mut db, None, true)?.unwrap().id, fresh);
        assert_eq!(job_store::next(&mut db, None, true)?.unwrap().id, 21);
        let expected = job_store::provider_cursor(&db, 21)?;
        job_store::checkpoint_provider_window(&mut db, &expected, "second-window", None, 0)?;
        assert!(crate::uploads::reclaim_payload(&mut db, &[], 0)?);
        assert!(!game_payload_store::output_available(&db, "provider")?);
        assert_eq!(job_store::next(&mut db, None, true)?.unwrap().id, 21);
        game_payload_store::reserve_output(&db, 21, "legacy-second", "second", Kind::Provider, 1)?;
        game_payload_store::append(&mut db, "legacy-second", 0, b"2")?;
        let expected = job_store::provider_cursor(&db, 21)?;
        job_store::checkpoint_provider_window(&mut db, &expected, "second-window", Some("legacy-second"), 0)?;
        assert_eq!(game_payload_store::read_chunk(&db, "legacy-second", 0)?, b"2");
        Ok(())
    }

    #[test]
    fn stopped_migration_preserves_each_payload_role_and_existing_receipt() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("retained.sqlite3");
        let uploads = path.with_extension("uploads");
        fs::create_dir(&uploads)?;
        let db = Database::predecessor(&path, 81)?;
        let source = "[White \"Learner\"]\n[Black \"Other\"]\n[Result \"1-0\"]\n\n1. e4 1-0";
        let game = crate::games::archive_game(
            crate::chess::parse_pgn(source, false, 1)?.remove(0)?,
            "Learner",
        )?;
        crate::games::accept_game(&db, &game)?;
        let game = game.game.id;

        let sources: [(i64, &str, &str, &str, &[u8], i64); 4] = [
            (
                10,
                "pgn",
                "upload",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                b"1. e4 *",
                5,
            ),
            (
                11,
                "chesscom",
                "new",
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                b"1. d4 *",
                6,
            ),
            (
                12,
                "archive",
                "capture_new",
                "cccccccccccccccccccccccccccccccc",
                b"{\"ply\":1}\n",
                9,
            ),
            (
                13,
                "archive",
                "compare_game",
                "dddddddddddddddddddddddddddddddd",
                b"{\"decisions\":[]}",
                2,
            ),
        ];
        for (id, provider, op, file, bytes, offset) in sources {
            fs::write(uploads.join(file), bytes)?;
            db.execute(
                "INSERT INTO jobs(id,provider,username,operation,status,cursor,upload_file,
                    detector_game,detector_version,window_offset,window_rejected,replay_upload)
                 VALUES (?1,?2,'Learner',?3,'failed','cursor',?4,?5,2,?6,3,?7)",
                params![
                    id,
                    provider,
                    op,
                    file,
                    (id >= 12).then_some(game.as_str()),
                    offset,
                    id == 10
                ],
            )?;
        }
        db.execute(
            "INSERT INTO game_upload_receipt(request,fingerprint,job) VALUES ('request','fingerprint',10)",
            [],
        )?;
        drop(db);
        Database::migrate_games(&path)?;
        let db = Database::init(&path)?;
        for (id, _provider, _op, file, bytes, offset) in sources {
            assert_eq!(fs::read(uploads.join(file))?, bytes);
            assert_eq!(
                game_payload_store::read_chunk(&db, &format!("legacy-{id}"), 0)?,
                bytes
            );
            let archived: (String, usize, String) = db.query_row(
                "SELECT source,bytes,digest FROM game_payload_legacy_archive WHERE job=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            assert_eq!(
                archived,
                (
                    file.into(),
                    bytes.len(),
                    format!("{:x}", Sha256::digest(bytes))
                )
            );
            let checkpoint = db.query_row(
                "SELECT detector_game,detector_version,cursor,window_offset,window_rejected,
                        replay_upload,status FROM jobs WHERE id=?1",
                [id],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, bool>(5)?,
                        row.get::<_, String>(6)?,
                    ))
                },
            )?;
            assert_eq!(
                checkpoint,
                (
                    (id >= 12).then_some(game.clone()),
                    2,
                    "cursor".into(),
                    offset,
                    3,
                    id == 10,
                    "failed".into()
                )
            );
        }
        let retained: (usize, usize, usize, usize) = db.query_row(
            "SELECT files,bytes,worker_files,worker_bytes FROM game_payload_quota",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        assert_eq!(
            retained,
            (4, sources.iter().map(|source| source.4.len()).sum(), 0, 0)
        );
        assert!(
            game_payload_store::reserve(&db, "new-manual", Kind::Pgn, 1, 0)
                .unwrap_err()
                .is::<game_payload_store::Unavailable>()
        );
        db.execute(
            "INSERT INTO jobs(provider,username,operation,status) VALUES ('lichess','new-account','new','queued')",
            [],
        )?;
        let fresh = db.last_insert_rowid();
        assert!(game_payload_store::admit_output(&db, fresh, "provider")?);
        game_payload_store::reserve_output(
            &db, fresh, "worker-recovery", "next-window", Kind::Provider, Kind::Provider.limit(),
        )?;
        let receipt = db.query_row(
            "SELECT request,fingerprint,job FROM game_upload_receipt",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )?;
        assert_eq!(receipt, ("request".into(), "fingerprint".into(), 10));
        Ok(())
    }
}
