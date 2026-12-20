//! The accepted opening miss, plus bounded completion evidence for Queue.
use anyhow::Result;
use rand::Rng;
use rusqlite::{Connection, OptionalExtension};

const MIN_COMPLETIONS: usize = 3;
const MAX_COMPLETIONS: usize = 15;
const RECENT_LIMIT: usize = MAX_COMPLETIONS + 1;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Address {
    pub line: String,
    pub version: String,
    pub route_epoch: i64,
    pub ply: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Miss {
    pub route: Address,
    pub card: String,
    pub answer_version: String,
    pub epoch: i64,
    pub assessment: i64,
    pub after: i64,
    required: usize,
}

/// Study looks up only the authoritative miss identity at its issued target.
pub(crate) fn issued_checkpoint(
    db: &Connection, route: &Address, card: &str, answer_version: &str, epoch: i64,
) -> Result<Option<i64>> {
    db.query_row(
        "SELECT assessment FROM opening_route_miss
         WHERE (line,version,route_epoch,ply,card,answer_version,reply_epoch)=(?1,?2,?3,?4,?5,?6,?7)",
        (&route.line, &route.version, route.route_epoch, route.ply, card, answer_version, epoch),
        |row| row.get(0),
    ).optional().map_err(Into::into)
}

pub(crate) fn route_is_paused(db: &Connection, line: &str, version: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM current_opening_route_pause WHERE line=?1 AND version=?2)",
        (line, version), |row| row.get(0),
    )?)
}

pub(crate) fn for_route(db: &Connection, line: &str, version: &str) -> Result<Option<Miss>> {
    db.query_row(
        "SELECT ply,card,answer_version,reply_epoch,assessment,after_completion,route_epoch,required_completions
         FROM opening_route_miss m WHERE line=?1 AND version=?2
           AND EXISTS(SELECT 1 FROM current_opening_route_pause p WHERE (p.line,p.version)=(m.line,m.version))",
        (line, version),
        |row| {
            Ok(Miss {
                route: Address { line: line.to_owned(), version: version.to_owned(), route_epoch: row.get(6)?, ply: row.get(0)? },
                card: row.get(1)?,
                answer_version: row.get(2)?,
                epoch: row.get(3)?,
                assessment: row.get(4)?,
                after: row.get(5)?,
                required: row.get(7)?,
            })
        },
    ).optional().map_err(Into::into)
}

pub(crate) fn completion_basis(db: &Connection) -> Result<i64> {
    Ok(db.query_row(
        "SELECT value FROM study_completion_clock WHERE singleton=1",
        [],
        |row| row.get(0),
    )?)
}

pub(crate) fn record(
    db: &Connection,
    route: &Address,
    card: &str,
    answer_version: &str,
    epoch: i64,
    assessment: i64,
    replaces: Option<i64>,
    completion_basis: i64,
) -> Result<()> {
    let required = rand::rng().random_range(MIN_COMPLETIONS..=MAX_COMPLETIONS);
    let wrote = db.execute(
        "INSERT INTO opening_route_miss(line,version,route_epoch,ply,card,answer_version,reply_epoch,assessment,after_completion,required_completions)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?10,?11)
         ON CONFLICT(line) DO UPDATE SET version=excluded.version,route_epoch=excluded.route_epoch,ply=excluded.ply,card=excluded.card,
           answer_version=excluded.answer_version,reply_epoch=excluded.reply_epoch,assessment=excluded.assessment,
           after_completion=excluded.after_completion, required_completions=excluded.required_completions
         WHERE opening_route_miss.assessment IS ?9 OR opening_route_miss.version<>excluded.version
            OR opening_route_miss.route_epoch<>excluded.route_epoch
            OR NOT EXISTS(SELECT 1 FROM current_opening_route_pause p
                          WHERE (p.line,p.version)=(opening_route_miss.line,opening_route_miss.version))",
        (&route.line, &route.version, route.route_epoch, route.ply, card, answer_version, epoch, assessment, replaces, completion_basis, required),
    )?;
    anyhow::ensure!(wrote == 1, crate::study::Conflict::Attempt);
    Ok(())
}

pub(crate) fn accept_correct(
    db: &Connection, route: &Address, card: &str, answer_version: &str, assessment: i64,
) -> Result<bool> {
    let changed = db.execute(
        "DELETE FROM opening_route_miss WHERE (line,version,route_epoch,ply)=(?1,?2,?3,?4)
           AND card=?5 AND answer_version=?6 AND assessment=?7",
        (&route.line, &route.version, route.route_epoch, route.ply, card, answer_version, assessment),
    )?;
    Ok(changed != 0)
}

pub(crate) fn recent(db: &Connection) -> Result<Vec<(String, i64)>> {
    let mut query = db.prepare_cached(
        "SELECT card,completed FROM study_recent_completion ORDER BY completed DESC LIMIT ?1",
    )?;
    let rows = query.query_map([RECENT_LIMIT], |row| Ok((row.get(0)?, row.get(1)?)))?;
    rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
}

fn threshold(recent: &[(String, i64)], except: &str, required: usize) -> i64 {
    recent.iter().filter(|(card, _)| card != except).nth(required - 1).map_or(0, |(_, seq)| *seq)
}

pub(crate) fn ready(miss: &Miss, recent: &[(String, i64)]) -> bool {
    threshold(recent, &miss.card, miss.required) > miss.after
}

pub(crate) fn offer(
    db: &Connection, assessment: i64, card: &str,
) -> Result<Option<Miss>> {
    db.query_row(
        "SELECT m.line,m.version,m.ply,m.answer_version,m.reply_epoch,m.after_completion,m.route_epoch,m.required_completions
         FROM opening_route_miss m WHERE m.assessment=?1 AND m.card=?2
          AND EXISTS(SELECT 1 FROM current_opening_route_pause p WHERE (p.line,p.version)=(m.line,m.version))",
        (assessment, card),
        |row| Ok(Miss {
            route: Address { line: row.get(0)?, version: row.get(1)?, route_epoch: row.get(6)?, ply: row.get(2)? },
            card: card.to_owned(),
            answer_version: row.get(3)?,
            epoch: row.get(4)?,
            assessment,
            after: row.get(5)?,
            required: row.get(7)?,
        }),
    ).optional().map_err(Into::into)
}

pub(crate) struct Candidate {
    pub card: String,
    pub availability: i64,
    pub schedule: i64,
    pub assessment: i64,
    pub after: i64,
}

pub(crate) fn candidate_page(
    db: &Connection,
    day: &str,
    limit: usize,
    focus: Option<(&str, &str, Option<&str>)>,
    recent: &[(String, i64)],
    after: (i64, i64),
) -> Result<(Vec<Candidate>, Option<(i64, i64)>)> {
    // A global page can only contain keys from the first page of each
    // indexed spacing range. Hydrate at most one merged page.
    let mut ranges = db.prepare_cached(
        "SELECT after_completion,assessment
         FROM opening_route_miss INDEXED BY opening_route_miss_spacing
         WHERE required_completions=?1 AND after_completion<?2
           AND (after_completion,assessment)>(?3,?4)
         ORDER BY after_completion,assessment LIMIT ?5",
    )?;
    let mut keys = Vec::new();
    for required in MIN_COMPLETIONS..=MAX_COMPLETIONS.min(recent.len()) {
        let cutoff = recent[required - 1].1;
        let rows = ranges.query_map((required, cutoff, after.0, after.1, limit), |row| {
            Ok(((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?), required))
        })?;
        for row in rows {
            keys.push(row?);
        }
    }
    keys.sort_unstable_by_key(|(key, _)| *key);
    keys.truncate(limit);
    let next = keys.last().filter(|_| keys.len() == limit).map(|(key, _)| *key);
    let mut query = db.prepare_cached(
        "SELECT m.card,p.availability_version,p.schedule_version
         FROM opening_route_miss m JOIN prepared_queue p ON p.card_id=m.card
         WHERE m.assessment=?1 AND p.active=1
           AND EXISTS(SELECT 1 FROM current_opening_route_pause x WHERE (x.line,x.version)=(m.line,m.version))
           AND EXISTS(SELECT 1 FROM active_opening_routes a WHERE a.id=m.line
                      AND (?3 IS NULL OR (a.repertoire_id=?3 AND a.color=?4))
                      AND (?5 IS NULL OR a.id=?5))
           AND NOT EXISTS(SELECT 1 FROM study_card_holds h
               WHERE h.card=m.card AND (h.until_day IS NULL OR h.until_day>?2))",
    )?;
    let (repertoire, color, line) = focus.map_or((None,None,None), |(r,c,l)| (Some(r),Some(c),l));
    let mut offers = Vec::new();
    for ((after, assessment), required) in keys {
        let row = query.query_row((assessment, day, repertoire, color, line), |row| {
            Ok((row.get::<_, String>(0)?, row.get(1)?, row.get(2)?))
        }).optional()?;
        if let Some((card, availability, schedule)) = row
            && threshold(recent, &card, required) > after
        {
            offers.push(Candidate { card, availability, schedule, assessment, after });
        }
    }
    Ok((offers, next))
}

pub(crate) fn has_pending(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM opening_route_miss WHERE after_completion>=0)", [],
        |row| row.get(0),
    )?)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct CompletionChanges {
    pub opening_changed: bool,
    pub capture_changed: bool,
}

pub(crate) fn completed(db: &Connection, card: &str) -> Result<CompletionChanges> {
    let capture_pending: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM queue_capture_recall LIMIT 1)", [], |row| row.get(0),
    )?;
    if !has_pending(db)? && !capture_pending {
        return Ok(CompletionChanges::default());
    }
    let before = recent(db)?;
    let clock: i64 = db.query_row(
        "UPDATE study_completion_clock SET value=value+1 WHERE singleton=1 RETURNING value",
        [],
        |row| row.get(0),
    )?;
    db.execute(
        "INSERT INTO study_recent_completion VALUES(?1,?2)
         ON CONFLICT(card) DO UPDATE SET completed=excluded.completed",
        (card,clock),
    )?;
    if let Some((oldest, _)) = before.get(RECENT_LIMIT - 1).filter(|_| !before.iter().any(|(prior, _)| prior == card)) {
        db.execute("DELETE FROM study_recent_completion WHERE card=?1", [oldest])?;
    }
    let after = recent(db)?;
    let mut common = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM opening_route_miss INDEXED BY opening_route_miss_spacing
           WHERE required_completions=?1 AND after_completion>=?2 AND after_completion<?3)",
    )?;
    let mut by_card = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM opening_route_miss INDEXED BY opening_route_miss_card_spacing
           WHERE required_completions=?1 AND card=?2 AND after_completion>=?3 AND after_completion<?4)",
    )?;
    let mut capture_common = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM queue_capture_recall INDEXED BY queue_capture_recall_spacing
           WHERE required=?1 AND after_completion>=?2 AND after_completion<?3)",
    )?;
    let mut capture_by_card = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM queue_capture_recall INDEXED BY queue_capture_recall_card_spacing
           WHERE required=?1 AND card=?2 AND after_completion>=?3 AND after_completion<?4)",
    )?;
    let mut changes = CompletionChanges::default();
    for required in MIN_COMPLETIONS..=MAX_COMPLETIONS.min(after.len()) {
        let prior = threshold(&before, "", required);
        let current = threshold(&after, "", required);
        // As in preparation, a common cutoff may include a card that has
        // to exclude itself. Issuance always checks the exact cutoff.
        if current > prior {
            if !changes.opening_changed { changes.opening_changed = common.query_row((required, prior, current), |row| row.get(0))?; }
            if !changes.capture_changed { changes.capture_changed = capture_common.query_row((required, prior, current), |row| row.get(0))?; }
        }
        let exceptions: std::collections::BTreeSet<_> =
            before.iter().take(required).chain(after.iter().take(required))
                .map(|(card, _)| card.as_str()).collect();
        for except in exceptions {
            let prior = threshold(&before, except, required);
            let current = threshold(&after, except, required);
            if current > prior {
                if !changes.opening_changed { changes.opening_changed = by_card.query_row((required, except, prior, current), |row| row.get(0))?; }
                if !changes.capture_changed { changes.capture_changed = capture_by_card.query_row((required, except, prior, current), |row| row.get(0))?; }
            }
        }
        if changes.opening_changed && changes.capture_changed { break; }
    }
    Ok(changes)
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::{catalog, chess, db::Database, review, study, study_store};
    use anyhow::Context;

    #[test]
    fn capture_obligations_advance_the_distinct_completion_clock() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE opening_route_miss(required_completions INTEGER,card TEXT,after_completion INTEGER,assessment INTEGER);
            CREATE INDEX opening_route_miss_spacing ON opening_route_miss(required_completions,after_completion,assessment);
            CREATE INDEX opening_route_miss_card_spacing ON opening_route_miss(required_completions,card,after_completion,assessment);
            CREATE TABLE queue_capture_recall(generation INTEGER PRIMARY KEY,card TEXT UNIQUE,version TEXT,after_completion INTEGER,required INTEGER);
            CREATE INDEX queue_capture_recall_spacing ON queue_capture_recall(required,after_completion,generation);
            CREATE INDEX queue_capture_recall_card_spacing ON queue_capture_recall(required,card,after_completion,generation);
            CREATE TABLE study_completion_clock(singleton INTEGER PRIMARY KEY,value INTEGER);
            INSERT INTO study_completion_clock VALUES(1,0);
            CREATE TABLE study_recent_completion(card TEXT PRIMARY KEY,completed INTEGER UNIQUE);
            ")?;
        assert_eq!(completed(&db, "ignored")?, CompletionChanges::default());
        assert_eq!(completion_basis(&db)?, 0);
        db.execute("INSERT INTO queue_capture_recall VALUES(1,'target','v1',0,3)", [])?;
        assert_eq!(completed(&db, "one")?, CompletionChanges::default());
        assert_eq!(completed(&db, "one")?, CompletionChanges::default());
        assert_eq!(completed(&db, "two")?, CompletionChanges::default());
        assert_eq!(completed(&db, "three")?, CompletionChanges { opening_changed: false, capture_changed: true });
        assert_eq!(completion_basis(&db)?, 4);
        assert_eq!(threshold(&recent(&db)?, "target", 3), 2);
        Ok(())
    }

    #[test]
    fn a_new_miss_restarts_spacing_and_repeated_cards_count_once() -> Result<()> {
        let files = tempfile::tempdir()?;
        let mut db = Database::init(&files.path().join("remiss-completion-clock.sqlite3"))?;
        let line = catalog::save_opening(
            &db, &catalog::OpeningInput {
                name: "Opening retry clock".into(), color: "white".into(),
                route: chess::parse_gap_pgn("1. e4 *")?.main, start_at: 0,
            }, None,
        )?;
        let (card, version, epoch, raw): (String, String, i64, String) = db.query_row(
            "SELECT c.id,c.answer_version,r.epoch,a.route FROM cards c
             JOIN current_opening_catalog_reply r ON r.card=c.id
             JOIN active_opening_routes a ON a.id=?1 WHERE c.repertoire_id=?1",
            [&line], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)),
        )?;
        let address = Address {
            route_epoch: crate::opening_catalog::line_epoch(&db, &line)?.context("current route")?,
            line, version: chess::id(&[&raw]), ply: 0,
        };
        let make_miss = |db: &Connection, replaces, required| -> Result<i64> {
            db.execute("INSERT INTO attempts(card_id) VALUES(?1)", [&card])?;
            let assessment = db.last_insert_rowid();
            record(db, &address, &card, &version, epoch, assessment, replaces, completion_basis(db)?)?;
            db.execute(
                "UPDATE opening_route_miss SET required_completions=?1 WHERE assessment=?2",
                (required, assessment),
            )?;
            Ok(assessment)
        };
        let first = make_miss(&db, None, MIN_COMPLETIONS)?;
        let ready_now = |db: &Connection| -> Result<bool> {
            let miss = for_route(db, &address.line, &address.version)?.context("one outstanding route miss")?;
            Ok(ready(&miss, &recent(db)?))
        };
        let dataset = crate::db::dataset(&db)?;
        let fen = chess::fen(&chess::position("")?);
        let others: Vec<_> = (0..MAX_COMPLETIONS).map(|i| format!("other-{i:02}")).collect();
        for other in &others {
            db.execute(
                "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                 VALUES(?1,'tactic',?1,'white',?2,?1,json_array('e2e4'))",
                (other,&fen),
            )?;
        }
        let finish_other = |db: &mut Connection, other: &str| -> Result<i64> {
            study_store::issue(db, Some((other,"tactic")))?;
            let attempt = study_store::state(db)?.context("issued separate tactic assessment")?;
            review::answer(db, study::AnswerIntentV1 {
                attempt, dataset: dataset.clone(), action: study::AnswerAction::Play("e2e4".into()),
            })?;
            Ok(attempt)
        };
        assert!(!ready_now(&db)?);
        finish_other(&mut db, &others[0])?;
        finish_other(&mut db, &others[1])?;
        finish_other(&mut db, &others[2])?;
        assert!(ready_now(&db)?);
        let second = make_miss(&db, Some(first), MAX_COMPLETIONS)?;
        assert_ne!(second,first);
        assert!(!accept_correct(&db, &address, &card, &version, first)?);
        assert!(!ready_now(&db)?, "the new assessment must wait on new completions");
        let a1 = finish_other(&mut db, &others[0])?;
        let a2 = finish_other(&mut db, &others[0])?;
        assert_ne!(a1,a2);
        finish_other(&mut db, &others[1])?;
        assert!(!ready_now(&db)?, "three accepted assessments of two cards do not release the re-miss");
        for other in &others[2..MAX_COMPLETIONS - 1] {
            finish_other(&mut db, other)?;
        }
        completed(&db, &card)?;
        assert!(!ready_now(&db)?, "the retried card cannot be its own fifteenth completion");
        finish_other(&mut db, &others[MAX_COMPLETIONS - 1])?;
        assert!(ready_now(&db)?);
        assert_eq!(recent(&db)?.len(), RECENT_LIMIT);
        assert!(accept_correct(&db, &address, &card, &version, second)?);
        assert!(for_route(&db, &address.line, &address.version)?.is_none());
        Ok(())
    }
}
