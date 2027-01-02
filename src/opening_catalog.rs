//! Publication of the current authored repertoire. Generations stage visibility;
//! durable route, card and accepted Study identities remain immutable.
use crate::catalog::{self, OpeningCard, OpeningPlan};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};

/// An addressed authored line and the exact move prefix verified in the game.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct MissRoute {
    pub line: String,
    pub root: String,
    pub moves: Vec<String>,
}

pub(crate) mod daily_reads;
pub(crate) mod study_content;

pub(crate) fn head(db: &Connection, repertoire: &str, color: &str) -> Result<i64> {
    Ok(db.query_row(
        "SELECT generation FROM opening_catalog_head WHERE (repertoire,color)=(?1,?2)",
        (repertoire, color),
        |row| row.get(0),
    )?)
}

pub(crate) fn reply_revision(db: &Connection, repertoire: &str) -> Result<i64> {
    catalog::authored_reply_revision(db, repertoire)
}

pub(crate) fn reserve(db: &Connection, repertoire: &str, color: &str) -> Result<i64> {
    Ok(db.query_row(
        "UPDATE opening_catalog_sequence SET value=value+1 WHERE singleton=1
         AND EXISTS(SELECT 1 FROM opening_catalog_head WHERE (repertoire,color)=(?1,?2))
         RETURNING value",
        (repertoire, color),
        |row| row.get(0),
    )?)
}

pub(crate) fn line_epoch(db: &Connection, line: &str) -> Result<Option<i64>> {
    Ok(db.query_row(
        "SELECT epoch FROM active_opening_route_identity WHERE id=?1",
        [line], |row| row.get(0),
    ).optional()?)
}

pub(crate) fn reply_epoch(db: &Connection, card: &str) -> Result<Option<i64>> {
    Ok(db
        .query_row(
            "SELECT m.epoch FROM cards c
             CROSS JOIN opening_catalog_head h
               ON (h.repertoire,h.color)=(coalesce(c.repertoire_id,''),c.color)
             CROSS JOIN opening_catalog_reply m
               ON (m.repertoire,m.color,m.generation,m.card)=(h.repertoire,h.color,h.generation,c.id)
             WHERE c.id=?1 AND c.kind='opening' AND m.quarantined=0",
            [card],
            |row| row.get(0),
        )
        .optional()?)
}

pub(crate) fn has_published_reply(db: &Connection, card: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM current_opening_cards WHERE id=?1)",
        [card],
        |row| row.get(0),
    )?)
}

pub(crate) fn stage_line(
    db: &Connection,
    repertoire: &str,
    color: &str,
    generation: i64,
    id: &str,
) -> Result<()> {
    let changed = db.execute(
        "INSERT INTO opening_catalog_line
         SELECT m.repertoire,m.color,?3,m.line,m.drill_root,m.drill_path
         FROM opening_catalog_head h CROSS JOIN opening_catalog_line m
         ON (m.repertoire,m.color,m.generation)=(h.repertoire,h.color,h.generation)
         WHERE (h.repertoire,h.color,m.line)=(?1,?2,?4)
         ON CONFLICT DO NOTHING",
        (repertoire, color, generation, id),
    )?;
    anyhow::ensure!(
        changed == 1 || stage_line_exists(db, repertoire, color, generation, id)?,
        "Source line left the current repertoire"
    );
    Ok(())
}

fn stage_line_exists(
    db: &Connection,
    repertoire: &str,
    color: &str,
    generation: i64,
    id: &str,
) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM opening_catalog_line
         WHERE (repertoire,color,generation,line)=(?1,?2,?3,?4))",
        (repertoire, color, generation, id),
        |row| row.get(0),
    )?)
}

pub(crate) fn stage_route(
    db: &Connection,
    repertoire: &str,
    color: &str,
    generation: i64,
    route: &OpeningPlan,
) -> Result<String> {
    anyhow::ensure!(
        route.color == color,
        "Staged route has the wrong practice color"
    );
    let (id, _) = catalog::opening_destination(db, route, Some(repertoire))?;
    stage_addition(db, repertoire, color, generation, route, &id)?;
    Ok(id)
}

pub(crate) fn stage_addition(
    db: &Connection, repertoire: &str, color: &str, generation: i64,
    route: &OpeningPlan, id: &str,
) -> Result<()> {
    if stage_line_exists(db, repertoire, color, generation, id)? {
        return Ok(());
    }
    catalog::insert_line_payload(db, route, repertoire, id, true)?;
    db.execute(
        "INSERT INTO opening_catalog_line
         SELECT repertoire_id,color,?3,id,drill_root,drill_path
         FROM opening_drill_path_input WHERE (repertoire_id,color,id)=(?1,?2,?4)
         ON CONFLICT DO NOTHING",
        (repertoire, color, generation, id),
    )?;
    db.execute(
        "INSERT INTO opening_catalog_route_label(generation,line,name) VALUES(?1,?2,?3)
         ON CONFLICT DO NOTHING",
        (generation, id, &route.name),
    )?;
    anyhow::ensure!(stage_line_exists(db, repertoire, color, generation, id)?, catalog::RouteUnavailable);
    Ok(())
}

/// Change a disposable fixture's route payload and its derived membership
/// to simulate corrupt retained state after migration. Production authoring never edits bytes
/// under the identity of a published route.
#[cfg(test)]
pub(crate) fn set_test_canonical_route(
    db: &Connection,
    line: &str,
    route: Option<&str>,
) -> Result<()> {
    db.execute(
        "UPDATE openings SET canonical_route=?2 WHERE id=?1",
        (line, route),
    )?;
    db.execute(
        "UPDATE opening_catalog_line
         SET (drill_root,drill_path)=(
             SELECT drill_root,drill_path FROM opening_drill_path_input WHERE id=?1
         ) WHERE line=?1",
        [line],
    )?;
    Ok(())
}

pub(crate) fn stage_reply_payload(
    db: &Connection,
    repertoire: &str,
    name: &str,
    color: &str,
    card: &OpeningCard,
) -> Result<String> {
    let id = card.id(repertoire);
    catalog::insert_reply_payload(db, name, color, repertoire, &id, card, true)?;
    Ok(id)
}

pub(crate) fn stage_line_card(db: &Connection, line: &str, card: &str) -> Result<()> {
    db.execute(
        "INSERT OR IGNORE INTO opening_reply_line(card,line) VALUES(?1,?2)",
        (card, line),
    )?;
    Ok(())
}

pub(crate) fn stage_reply(
    db: &Connection,
    repertoire: &str,
    color: &str,
    generation: i64,
    id: &str,
    context: Option<&str>,
) -> Result<()> {
    stage_reply_visibility(
        db,
        (repertoire, color, generation),
        id,
        context,
        ReplyPublication::Retained,
    )
}

/// The explicitly authored replacement may reuse an immutable reply version
/// held by an earlier import. Its new membership carries this authorization.
pub(crate) fn stage_replacement_reply(
    db: &Connection,
    repertoire: &str,
    color: &str,
    generation: i64,
    id: &str,
    title: &str,
    context: Option<&str>,
) -> Result<()> {
    stage_reply_visibility(
        db,
        (repertoire, color, generation),
        id,
        context,
        ReplyPublication::Replacement(title),
    )
}

enum ReplyPublication<'a> {
    Retained,
    Replacement(&'a str),
}

fn stage_reply_visibility(
    db: &Connection,
    (repertoire, color, generation): (&str, &str, i64),
    id: &str,
    context: Option<&str>,
    publication: ReplyPublication<'_>,
) -> Result<()> {
    let (replacement, title) = match publication {
        ReplyPublication::Retained => (false, None),
        ReplyPublication::Replacement(title) => (true, Some(title)),
    };
    let changed = db.execute(
        "INSERT INTO opening_catalog_reply
         SELECT h.repertoire,h.color,?3,c.id,c.position_id,
             CASE WHEN ?6 THEN 0 ELSE coalesce(old.quarantined,c.quarantined) END,
             CASE WHEN ?6 THEN ?3 ELSE coalesce(old.epoch,?3) END,
             coalesce(?5,old.context),coalesce(?7,old.title)
         FROM opening_catalog_head h CROSS JOIN cards c
         LEFT JOIN opening_catalog_reply old
         ON (old.repertoire,old.color,old.generation,old.card)=(h.repertoire,h.color,h.generation,c.id)
         WHERE (h.repertoire,h.color)=(?1,?2) AND (c.id,c.repertoire_id,c.color)=(?4,?1,?2)
           AND c.kind='opening'
         ON CONFLICT(repertoire,color,generation,card) DO UPDATE SET
             context=excluded.context,title=excluded.title
         WHERE (opening_catalog_reply.context,opening_catalog_reply.title) IS NOT (excluded.context,excluded.title)",
        (repertoire, color, generation, id, context, replacement, title),
    )?;
    anyhow::ensure!(
        changed == 1
            || db.query_row(
                "SELECT EXISTS(SELECT 1 FROM opening_catalog_reply
         WHERE (repertoire,color,generation,card)=(?1,?2,?3,?4))",
                (repertoire, color, generation, id),
                |row| row.get::<_, bool>(0),
            )?,
        "Source reply left the repertoire"
    );
    Ok(())
}

/// The caller owns the short writer transaction and the checked staging checkpoint.
pub(crate) fn publish(
    db: &Connection,
    repertoire: &str,
    color: &str,
    old_generation: i64,
    new_generation: i64,
    revision: i64,
    expected_reply_revision: i64,
) -> Result<bool> {
    if reply_revision(db, repertoire)? != expected_reply_revision {
        return Ok(false);
    }
    let changed = db.execute(
        "UPDATE opening_catalog_head SET generation=?4
         WHERE (repertoire,color,generation)=(?1,?2,?3)
           AND coalesce((SELECT revision FROM opening_line_revision WHERE repertoire=?1),0)=?5",
        (repertoire, color, old_generation, new_generation, revision),
    )?;
    if changed == 0 {
        return Ok(false);
    }
    db.execute(
        "INSERT INTO opening_line_revision VALUES(?1,1)
         ON CONFLICT(repertoire) DO UPDATE SET revision=revision+1",
        [repertoire],
    )?;
    db.execute(
        "INSERT INTO opening_catalog_publication(generation,revision)
         SELECT ?2,revision FROM opening_line_revision WHERE repertoire=?1",
        (repertoire, new_generation),
    )?;
    db.execute(
        "INSERT INTO coverage_revision VALUES(?1,1)
         ON CONFLICT(repertoire) DO UPDATE SET revision=revision+1",
        [repertoire],
    )?;
    Ok(true)
}

/// Reclaim visibility indices while keeping the immutable routes and cards used by history.
pub(crate) fn prune(
    db: &Connection,
    repertoire: &str,
    color: &str,
    generation: i64,
) -> Result<bool> {
    if head(db, repertoire, color)? == generation {
        return Ok(true);
    }
    // Reclaim derived references before deleting memberships. The archive
    // trigger must never turn a bounded prune into a full line deletion.
    let edges = db.execute(
        "DELETE FROM opening_line_edge WHERE (line,generation,ply) IN (
            SELECT line,generation,ply FROM opening_line_edge INDEXED BY opening_edge_at
            WHERE (repertoire,color,generation)=(?1,?2,?3) LIMIT 126
        )",(repertoire,color,generation))?;
    if edges != 0 {return Ok(false);}
    let removed_replies = db.execute(
        "DELETE FROM opening_catalog_reply WHERE (repertoire,color,generation,card) IN (
             SELECT repertoire,color,generation,card FROM opening_catalog_reply
             WHERE (repertoire,color,generation)=(?1,?2,?3) ORDER BY card LIMIT 126
         )",
        (repertoire, color, generation),
    )?;
    let available = 126 - removed_replies;
    if available < 2 {
        return Ok(false);
    }
    let removed_lines = db.execute(
        "DELETE FROM opening_catalog_line WHERE (repertoire,color,generation,line) IN (
             SELECT repertoire,color,generation,line FROM opening_catalog_line
             WHERE (repertoire,color,generation)=(?1,?2,?3) ORDER BY line LIMIT ?4
         )",
        (repertoire, color, generation, available / 2),
    )?;
    // Every removed line can also reclaim one Catalog membership identity.
    if removed_lines == available / 2 {
        return Ok(false);
    }
    let available = available - 2 * removed_lines;
    if available == 0 {
        return Ok(false);
    }
    let removed_drafts = db.execute(
        "DELETE FROM opening_catalog_route_label WHERE (generation,line) IN (
             SELECT generation,line FROM opening_catalog_route_label WHERE generation=?1
               AND NOT EXISTS(SELECT 1 FROM opening_catalog_publication WHERE generation=?1)
             ORDER BY line LIMIT ?2
         )",
        (generation, available),
    )?;
    Ok(removed_drafts < available)
}

/// This write changes current membership through the Catalog's archive trigger.
pub(crate) fn archive_line(db: &Connection, line: &str) -> Result<()> {
    db.execute("UPDATE openings SET archived=1 WHERE id=?1", [line])?;
    Ok(())
}

/// This write changes current membership through the Catalog's retirement trigger.
pub(crate) fn retire_reply(db: &Connection, card: &str) -> Result<()> {
    db.execute("UPDATE cards SET opening_retired=1 WHERE id=?1", [card])?;
    Ok(())
}

pub(crate) enum ReplyContext<'a> {
    Missing,
    Text(&'a str),
    Oversized,
}

/// Read live reply identities and bounded effective contexts in an addressed
/// generation. The caller owns the snapshot and the aggregate byte budget.
pub(crate) fn visit_replies(
    db: &Connection,
    repertoire: &str,
    color: &str,
    limit: usize,
    context_limit: usize,
    mut visit: impl FnMut(&str, ReplyContext<'_>) -> Result<()>,
) -> Result<()> {
    let mut query = db.prepare(
        "SELECT m.card,
                CASE WHEN length(CAST(coalesce(m.context,c.context) AS BLOB))<=?4
                     THEN coalesce(m.context,c.context) END,
                length(CAST(coalesce(m.context,c.context) AS BLOB))
         FROM opening_catalog_head h CROSS JOIN opening_catalog_reply m
         ON (m.repertoire,m.color,m.generation)=(h.repertoire,h.color,h.generation)
         CROSS JOIN cards c ON c.id=m.card
         WHERE (h.repertoire,h.color)=(?1,?2) ORDER BY m.card LIMIT ?3",
    )?;
    let mut rows = query.query((repertoire, color, limit, context_limit))?;
    while let Some(row) = rows.next()? {
        let card = row.get_ref(0)?.as_str()?;
        let context = match row.get::<_, Option<usize>>(2)? {
            None => ReplyContext::Missing,
            Some(bytes) if bytes > context_limit => ReplyContext::Oversized,
            Some(_) => ReplyContext::Text(row.get_ref(1)?.as_str()?),
        };
        visit(card, context)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{chess, db::Database, opening_replacement};

    fn plan(movement: &str) -> Result<OpeningPlan> {
        catalog::prepare_opening(&catalog::OpeningInput {
            name: "Opening".into(),
            color: "white".into(),
            start_at: 0,
            route: chess::Route {
                fen: String::new(),
                moves: vec![movement.into()],
            },
        })
    }

    #[test]
    fn migrate_and_publish_catalog_membership_without_rewriting_history() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("openings.sqlite3");
        let predecessor = Database::predecessor(&path, 47)?;
        let original = plan("e2e4")?;
        let old_line = catalog::apply_opening(&predecessor, &original, None, true)?;
        let original_reply = original.cards[0].id(&old_line);
        predecessor.execute("INSERT INTO learning VALUES(?1,1,2,3,4)", [&original_reply])?;
        drop(predecessor);
        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        assert_eq!(head(&db, &old_line, "white")?, 0);
        assert_eq!(reply_epoch(&db, &original_reply)?, Some(0));
        assert_eq!(catalog::openings(&db, "")?[0].id, old_line);
        let revision = opening_replacement::revision(&db, &old_line)?;
        let replies = reply_revision(&db, &old_line)?;
        let candidate = reserve(&db, &old_line, "white")?;
        let replacement = plan("d2d4")?;
        let before = db.total_changes();
        let new_line = stage_route(&db, &old_line, "white", candidate, &replacement)?;
        assert_eq!(db.total_changes() - before, 3);
        let before = db.total_changes();
        let new_reply =
            stage_reply_payload(&db, &old_line, "Opening", "white", &replacement.cards[0])?;
        assert_eq!(db.total_changes() - before, 1);
        stage_line_card(&db, &new_line, &new_reply)?;
        stage_reply(&db, &old_line, "white", candidate, &new_reply, None)?;
        assert_eq!(catalog::openings(&db, "")?[0].id, old_line);
        assert_eq!(reply_epoch(&db, &new_reply)?, None);
        assert_eq!(reply_revision(&db, &old_line)?, replies);

        let tx = db.transaction()?;
        assert!(!publish(
            &tx,
            &old_line,
            "white",
            0,
            candidate,
            revision,
            replies + 1
        )?);
        assert!(publish(
            &tx, &old_line, "white", 0, candidate, revision, replies
        )?);
        tx.commit()?;
        assert_eq!(catalog::openings(&db, "")?[0].id, new_line);
        assert_eq!(reply_epoch(&db, &new_reply)?, Some(candidate));
        assert_eq!(reply_epoch(&db, &original_reply)?, None);
        assert!(prune(&db, &old_line, "white", 0)?);
        assert_eq!(
            db.query_row(
                "SELECT due_at FROM learning WHERE card_id=?1",
                [&original_reply],
                |r| r.get::<_, i64>(0)
            )?,
            4
        );
        assert!(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM openings WHERE id=?1)",
            [&old_line],
            |r| r.get::<_, bool>(0)
        )?);
        Ok(())
    }
    #[test]
    fn applying_same_route_after_stage_uses_the_authorized_name() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let db = Database::init(&directory.path().join("openings.sqlite3"))?;
        let root = catalog::apply_opening(&db, &plan("e2e4")?, None, true)?;
        let generation = reserve(&db, &root, "white")?;
        let continuation = |name: &str| {
            catalog::prepare_opening(&catalog::OpeningInput {
                name: name.into(),
                color: "white".into(),
                start_at: 0,
                route: chess::Route {
                    fen: String::new(),
                    moves: vec!["e2e4".into(), "e7e5".into()],
                },
            })
        };
        let revision = opening_replacement::revision(&db, &root)?;
        let coverage = reply_revision(&db, &root)?;
        let staged = stage_route(
            &db,
            &root,
            "white",
            generation,
            &continuation("Unaccepted draft")?,
        )?;
        assert_eq!(catalog::openings(&db, "")?.len(), 1);
        let ordinary =
            catalog::apply_opening(&db, &continuation("Accepted variation")?, Some(&root), true)?;
        assert_eq!(ordinary, staged);
        assert!(!publish(
            &db, &root, "white", 0, generation, revision, coverage
        )?);
        let lines = catalog::openings(&db, "")?;
        assert_eq!(
            lines.iter().find(|line| line.id == ordinary).unwrap().name,
            "Accepted variation"
        );
        assert!(prune(&db, &root, "white", generation)?);
        assert_eq!(catalog::openings(&db, "")?.len(), 2);
        Ok(())
    }

    #[test]
    fn published_route_labels_survive_archival_and_failed_drafts_stay_invisible() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = Database::init(&directory.path().join("openings.sqlite3"))?;
        let root_plan = plan("e2e4")?;
        let root = catalog::apply_opening(&db, &root_plan, None, true)?;
        let root_reply = root_plan.cards[0].id(&root);
        let variation = |name: &str, reply: &str| {
            catalog::prepare_opening(&catalog::OpeningInput {
                name: name.into(),
                color: "white".into(),
                start_at: 0,
                route: chess::Route {
                    fen: String::new(),
                    moves: vec!["e2e4".into(), reply.into()],
                },
            })
        };
        let archived = catalog::apply_opening(
            &db,
            &variation("Creation label", "e7e5")?,
            Some(&root),
            true,
        )?;
        archive_line(&db, &archived)?;
        let label = |db: &Connection, line: &str| -> Result<Option<(String, bool)>> {
            Ok(db
                .query_row(
                    "SELECT name,archived FROM saved_opening_versions WHERE id=?1",
                    [line],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?)
        };

        let failed = reserve(&db, &root, "white")?;
        assert_eq!(
            stage_route(
                &db,
                &root,
                "white",
                failed,
                &variation("Failed label", "e7e5")?
            )?,
            archived
        );
        let draft = stage_route(
            &db,
            &root,
            "white",
            failed,
            &variation("Unpublished route", "e7e6")?,
        )?;
        assert_eq!(
            label(&db, &archived)?,
            Some(("Creation label".into(), true))
        );
        assert_eq!(label(&db, &draft)?, None);
        assert!(prune(&db, &root, "white", failed)?);
        assert_eq!(label(&db, &draft)?, None);
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM opening_catalog_route_label WHERE generation=?1",
                [failed],
                |row| row.get::<_, usize>(0)
            )?,
            0
        );

        let first = reserve(&db, &root, "white")?;
        assert_eq!(
            stage_route(
                &db,
                &root,
                "white",
                first,
                &variation("Published label", "e7e5")?
            )?,
            archived
        );
        let replacement = stage_route(
            &db,
            &root,
            "white",
            first,
            &variation("Published draft", "e7e6")?,
        )?;
        assert_eq!(replacement, draft);
        stage_line(&db, &root, "white", first, &root)?;
        stage_reply(&db, &root, "white", first, &root_reply, None)?;
        let tx = db.transaction()?;
        assert!(publish(
            &tx,
            &root,
            "white",
            0,
            first,
            opening_replacement::revision(&tx, &root)?,
            reply_revision(&tx, &root)?
        )?);
        tx.commit()?;
        assert_eq!(
            label(&db, &archived)?,
            Some(("Published label".into(), false))
        );
        assert_eq!(label(&db, &draft)?, Some(("Published draft".into(), false)));

        let second = reserve(&db, &root, "white")?;
        stage_line(&db, &root, "white", second, &root)?;
        stage_reply(&db, &root, "white", second, &root_reply, None)?;
        let tx = db.transaction()?;
        assert!(publish(
            &tx,
            &root,
            "white",
            first,
            second,
            opening_replacement::revision(&tx, &root)?,
            reply_revision(&tx, &root)?
        )?);
        tx.commit()?;
        assert!(prune(&db, &root, "white", first)?);
        assert_eq!(
            label(&db, &archived)?,
            Some(("Published label".into(), true))
        );
        assert_eq!(label(&db, &draft)?, Some(("Published draft".into(), true)));

        assert_eq!(
            catalog::apply_opening(
                &db,
                &variation("Ordinary reactivation", "e7e5")?,
                Some(&root),
                true
            )?,
            archived
        );
        archive_line(&db, &archived)?;
        assert_eq!(
            label(&db, &archived)?,
            Some(("Ordinary reactivation".into(), true))
        );
        assert_eq!(
            db.query_row(
                "SELECT name FROM openings WHERE id=?1",
                [&archived],
                |row| row.get::<_, String>(0)
            )?,
            "Creation label"
        );
        Ok(())
    }

    #[test]
    fn only_the_explicit_replacement_reauthors_a_predecessor_held_version() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let db = Database::init(&directory.path().join("openings.sqlite3"))?;
        let root = catalog::apply_opening(&db, &plan("e2e4")?, None, true)?;
        let replacement = plan("d2d4")?;
        let card = &replacement.cards[0];
        let held = stage_reply_payload(&db, &root, "Held reply", "white", card)?;
        db.execute("UPDATE cards SET quarantined=1 WHERE id=?1", [&held])?;
        let unreleased = plan("c2c4")?;
        let unreleased = stage_reply_payload(
            &db,
            &root,
            "Unreleased reply",
            "white",
            &unreleased.cards[0],
        )?;
        db.execute("UPDATE cards SET quarantined=1 WHERE id=?1", [&unreleased])?;
        let generation = reserve(&db, &root, "white")?;
        stage_reply(&db, &root, "white", generation, &unreleased, None)?;
        let saved_line = stage_route(&db, &root, "white", generation, &replacement)?;
        stage_line_card(&db, &saved_line, &held)?;
        stage_replacement_reply(
            &db,
            &root,
            "white",
            generation,
            &held,
            "Chosen replacement",
            None,
        )?;
        assert_eq!(reply_epoch(&db, &held)?, None);
        assert!(publish(
            &db,
            &root,
            "white",
            0,
            generation,
            opening_replacement::revision(&db, &root)?,
            reply_revision(&db, &root)?
        )?);
        assert_eq!(reply_epoch(&db, &held)?, Some(generation));
        assert!(
            db.query_row("SELECT quarantined FROM cards WHERE id=?1", [&held], |r| {
                r.get::<_, bool>(0)
            })?
        );
        assert_eq!(
            catalog::authored_reply_position(&db, &root, "white", &card.position)?
                .unwrap()
                .movement,
            "d2d4"
        );
        // The similarity reader sees the effective publication. The
        // retained hold still present in this generation remains excluded.
        assert_eq!(reply_epoch(&db, &unreleased)?, None);
        let snapshot = crate::repertoire_similarity::snapshot(&db, &root, "white")?;
        let replies = serde_json::to_value(snapshot)?;
        assert_eq!(replies["replies"].as_array().unwrap().len(), 1);
        assert_eq!(replies["replies"][0]["movement"], "d2d4");
        Ok(())
    }
}

/// Only active opening identities are needed for optional encounter capture.
pub(crate) fn encounter_keys(
    db: &Connection,
    budget: &mut usize,
    stopped: &dyn Fn() -> bool,
) -> Result<Vec<(String, String)>> {
    let mut keys = Vec::new();
    let mut bytes = 0;
    let mut query = db.prepare("SELECT id,position_id FROM active_cards WHERE kind='opening'")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let (card, position): (String, String) = (row.get(0)?, row.get(1)?);
        bytes += card.len() + 2 * position.len() + 3 * size_of::<String>();
        anyhow::ensure!(bytes <= *budget && !stopped(), "Encounter keys exceeded capture budget");
        keys.push((card, position));
    }
    *budget -= bytes;
    Ok(keys)
}
