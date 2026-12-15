//! The accepted opening miss, plus bounded completion evidence for Queue.
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};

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
        "SELECT ply,card,answer_version,reply_epoch,assessment,after_completion,route_epoch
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
    let wrote = db.execute(
        "INSERT INTO opening_route_miss(line,version,route_epoch,ply,card,answer_version,reply_epoch,assessment,after_completion)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?10)
         ON CONFLICT(line) DO UPDATE SET version=excluded.version,route_epoch=excluded.route_epoch,ply=excluded.ply,card=excluded.card,
           answer_version=excluded.answer_version,reply_epoch=excluded.reply_epoch,assessment=excluded.assessment,
           after_completion=excluded.after_completion
         WHERE opening_route_miss.assessment IS ?9 OR opening_route_miss.version<>excluded.version
            OR opening_route_miss.route_epoch<>excluded.route_epoch
            OR NOT EXISTS(SELECT 1 FROM current_opening_route_pause p
                          WHERE (p.line,p.version)=(opening_route_miss.line,opening_route_miss.version))",
        (&route.line, &route.version, route.route_epoch, route.ply, card, answer_version, epoch, assessment, replaces, completion_basis),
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
        "SELECT card,completed FROM study_recent_completion ORDER BY completed DESC LIMIT 4",
    )?;
    let rows = query.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
}

fn threshold(recent: &[(String, i64)], except: &str) -> i64 {
    recent.iter().filter(|(card, _)| card != except).nth(2).map_or(0, |(_, seq)| *seq)
}

pub(crate) fn ready(miss: &Miss, recent: &[(String, i64)]) -> bool {
    threshold(recent, &miss.card) > miss.after
}

pub(crate) fn offer(
    db: &Connection, assessment: i64, card: &str,
) -> Result<Option<Miss>> {
    db.query_row(
        "SELECT m.line,m.version,m.ply,m.answer_version,m.reply_epoch,m.after_completion,m.route_epoch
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
    let common = threshold(recent, "");
    if common == 0 {
        return Ok((Vec::new(), None));
    }
    let excluding_top = recent.get(3).map_or(0, |(_, seq)| *seq);
    let mut query = db.prepare_cached(
        "WITH page AS MATERIALIZED (
           SELECT line,version,card,assessment,after_completion
           FROM opening_route_miss INDEXED BY opening_route_miss_completion
           WHERE after_completion<?1 AND (after_completion,assessment)>(?11,?12)
           ORDER BY after_completion,assessment LIMIT ?7
         )
         SELECT m.card,p.availability_version,p.schedule_version,m.assessment,m.after_completion,
           coalesce(p.active=1
             AND (m.after_completion<?2 OR m.card NOT IN (?3,?4,?5))
             AND EXISTS(SELECT 1 FROM current_opening_route_pause x WHERE (x.line,x.version)=(m.line,m.version))
             AND EXISTS(SELECT 1 FROM active_opening_routes a WHERE a.id=m.line
                        AND (?8 IS NULL OR (a.repertoire_id=?8 AND a.color=?9))
                        AND (?10 IS NULL OR a.id=?10))
             AND NOT EXISTS(SELECT 1 FROM study_card_holds h
                 WHERE h.card=m.card AND (h.until_day IS NULL OR h.until_day>?6)),0)
         FROM page m LEFT JOIN prepared_queue p ON p.card_id=m.card
         ORDER BY m.after_completion,m.assessment",
    )?;
    let (repertoire, color, line) = focus.map_or((None,None,None), |(r,c,l)| (Some(r),Some(c),l));
    let mut rows = query.query((
        common, excluding_top, &recent[0].0, &recent[1].0, &recent[2].0, day, limit,
        repertoire, color, line, after.0, after.1,
    ))?;
    let mut offers = Vec::new();
    let mut count = 0;
    let mut cursor = after;
    while let Some(row) = rows.next()? {
        count += 1;
        cursor = (row.get(4)?, row.get(3)?);
        if row.get(5)? {
            offers.push(Candidate {
                card: row.get(0)?,
                availability: row.get(1)?,
                schedule: row.get(2)?,
                assessment: cursor.1,
                after: cursor.0,
            });
        }
    }
    Ok((offers, (count == limit).then_some(cursor)))
}

pub(crate) fn has_pending(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM opening_route_miss WHERE after_completion>=0)", [],
        |row| row.get(0),
    )?)
}

pub(crate) fn completed(db: &Connection, card: &str) -> Result<bool> {
    if !has_pending(db)? {
        return Ok(false);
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
    if let Some((oldest, _)) = before.get(3).filter(|_| !before.iter().any(|(prior, _)| prior == card)) {
        db.execute("DELETE FROM study_recent_completion WHERE card=?1", [oldest])?;
    }
    let after = recent(db)?;
    let exceptions: std::collections::BTreeSet<_> = before.iter().take(3).chain(after.iter().take(3))
        .map(|(card, _)| card.as_str()).collect();
    let crossed = |except: Option<&str>, from: i64, to: i64| -> Result<bool> {
        if to <= from { return Ok(false); }
        let mut query = db.prepare_cached(if except.is_some() {
            "SELECT EXISTS(SELECT 1 FROM opening_route_miss WHERE card=?3
               AND after_completion>=?1 AND after_completion<?2)"
        } else {
            "SELECT EXISTS(SELECT 1 FROM opening_route_miss WHERE after_completion>=?1 AND after_completion<?2)"
        })?;
        Ok(if let Some(except) = except {
            query.query_row((from,to,except), |row| row.get(0))?
        } else {
            query.query_row((from,to), |row| row.get(0))?
        })
    };
    // The indexed common threshold may request one extra rebuild. Must not
    // scan every matching obligation to prove that misses exclude their own
    // card. Offer preparation and issuance apply the exact distinct threshold.
    let mut dirty = crossed(None, threshold(&before,""), threshold(&after,""))?;
    for except in exceptions {
        dirty |= crossed(Some(except), threshold(&before,except), threshold(&after,except))?;
    }
    Ok(dirty)
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::{catalog, chess, db::Database, review, study, study_store};
    use anyhow::Context;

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
        let make_miss = |db: &Connection, replaces| -> Result<i64> {
            db.execute("INSERT INTO attempts(card_id) VALUES(?1)", [&card])?;
            let assessment = db.last_insert_rowid();
            record(db, &address, &card, &version, epoch, assessment, replaces, completion_basis(db)?)?;
            Ok(assessment)
        };
        let first = make_miss(&db, None)?;
        let ready_now = |db: &Connection| -> Result<bool> {
            let miss = for_route(db, &address.line, &address.version)?.context("one outstanding route miss")?;
            Ok(ready(&miss, &recent(db)?))
        };
        let dataset = crate::db::dataset(&db)?;
        let fen = chess::fen(&chess::position("")?);
        for other in ["a", "b", "c"] {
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
        finish_other(&mut db, "a")?;
        finish_other(&mut db, "b")?;
        finish_other(&mut db, "c")?;
        assert!(ready_now(&db)?);
        let second = make_miss(&db, Some(first))?;
        assert_ne!(second,first);
        assert!(!accept_correct(&db, &address, &card, &version, first)?);
        assert!(!ready_now(&db)?, "the new assessment must wait on new completions");
        let a1 = finish_other(&mut db, "a")?;
        let a2 = finish_other(&mut db, "a")?;
        assert_ne!(a1,a2);
        finish_other(&mut db, "b")?;
        assert!(!ready_now(&db)?, "three accepted assessments of two cards do not release the re-miss");
        finish_other(&mut db, "c")?;
        assert!(ready_now(&db)?);
        assert!(accept_correct(&db, &address, &card, &version, second)?);
        assert!(for_route(&db, &address.line, &address.version)?.is_none());
        Ok(())
    }
}
