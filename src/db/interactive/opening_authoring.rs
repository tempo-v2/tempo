//! Compose addressed Catalog, Learning and Queue effects in the caller's transaction.
use crate::{catalog, db, opening_catalog, opening_replacement, queue_store};
use anyhow::{Result, ensure};
use catalog::{
    ONLINE_WRITE_LIMIT, OPENING_LINE_WRITES, OPENING_REPLY_WRITES, OpeningCard, OpeningDestination,
    OpeningPlan, OverBudget, ReplyPublication, SavedOpening,
};
use opening_replacement::RETIRE_WRITES;
use rusqlite::{Connection, TransactionBehavior::Immediate};

fn reply_writes(
    db: &Connection,
    card: &str,
    publication: ReplyPublication,
    left: usize,
) -> Result<usize> {
    Ok(match publication {
        ReplyPublication::New => OPENING_REPLY_WRITES,
        ReplyPublication::Current => 0,
        ReplyPublication::Restored => 15 + queue_store::cancellation_write_cost(db, card, left)?,
    })
}

pub(crate) fn publication_writes(db: &Connection, card: &str, left: usize) -> Result<usize> {
    reply_writes(db, card, catalog::reply_publication(db, card)?, left)
}

fn apply_cards(
    db: &Connection,
    plan: &OpeningPlan,
    repertoire: Option<&str>,
    budget: Option<usize>,
    cards: &[OpeningCard],
    finish_line: bool,
) -> Result<SavedOpening> {
    let prepared =
        catalog::prepare_opening_write(db, plan, repertoire, budget, cards, finish_line)?;
    if let Some(limit) = budget {
        let mut writes = prepared.base_writes;
        ensure!(writes <= limit, OverBudget);
        for reply in &prepared.replies {
            writes += reply_writes(db, &reply.id, reply.publication, limit - writes)?;
            ensure!(writes <= limit, OverBudget);
        }
    }
    let before = db.total_changes();
    for reply in &prepared.replies {
        let restores = matches!(reply.publication, ReplyPublication::Restored);
        if restores {
            db::withdraw_opening_miss(db, &reply.id)?;
            queue_store::cancel(db, &reply.id)?;
        }
        prepared.publish_reply(db, reply)?;
        if restores {
            queue_store::activate_opening(db, &reply.id)?;
        }
    }
    let result = prepared.finish(db)?;
    if let Some(limit) = budget {
        ensure!(db.total_changes() - before <= limit as u64, OverBudget);
    }
    Ok(result)
}

pub(crate) fn apply_line(
    db: &Connection,
    plan: &OpeningPlan,
    repertoire: Option<&str>,
    budget: Option<usize>,
) -> Result<SavedOpening> {
    apply_cards(db, plan, repertoire, budget, &plan.cards, true)
}

pub(crate) fn apply_opening(
    db: &Connection,
    plan: &OpeningPlan,
    repertoire: Option<&str>,
    online: bool,
) -> Result<String> {
    Ok(apply_line(db, plan, repertoire, online.then_some(ONLINE_WRITE_LIMIT))?.id)
}

pub(crate) fn save_opening(
    db: &Connection,
    input: &catalog::OpeningInput,
    repertoire: Option<&str>,
) -> Result<String> {
    apply_opening(db, &catalog::prepare_opening(input)?, repertoire, false)
}

pub(crate) fn apply_in_destination(
    db: &mut Connection,
    plan: &OpeningPlan,
    destination: Option<&OpeningDestination>,
    source: Option<&str>,
    online: bool,
) -> Result<SavedOpening> {
    let tx = db.transaction_with_behavior(Immediate)?;
    let repertoire = match (destination, source) {
        (Some(OpeningDestination::Existing { repertoire_id }), None) => {
            catalog::existing_repertoire(&tx, repertoire_id, &plan.color)?;
            Some(repertoire_id.clone())
        }
        (Some(OpeningDestination::New) | None, None) => None,
        (None, Some(source)) => Some(catalog::branch_repertoire(&tx, source, &plan.color)?),
        (Some(_), Some(_)) => anyhow::bail!("Choose one opening destination."),
    };
    let result = apply_line(
        &tx,
        plan,
        repertoire.as_deref(),
        online.then_some(ONLINE_WRITE_LIMIT),
    )?;
    tx.commit()?;
    Ok(result)
}

pub(crate) enum OpeningBatch {
    More(usize),
    Finished(String),
}

pub(crate) fn apply_opening_batch(
    db: &Connection,
    plan: &OpeningPlan,
    repertoire: &str,
    offset: usize,
) -> Result<OpeningBatch> {
    ensure!(
        offset < plan.cards.len(),
        "Invalid opening batch checkpoint"
    );
    // Reserve the line, optional repertoire choice, final receipt and checkpoint effects.
    const RESPONSES_PER_TURN: usize =
        (ONLINE_WRITE_LIMIT - OPENING_LINE_WRITES - 1 - 2) / (OPENING_REPLY_WRITES + 1);
    let mut remaining = ONLINE_WRITE_LIMIT - OPENING_LINE_WRITES - 2;
    let mut end = offset;
    for card in plan.cards[offset..].iter().take(RESPONSES_PER_TURN) {
        let writes = 1 + publication_writes(db, &card.id(repertoire), remaining)?;
        if writes > remaining {
            break;
        }
        remaining -= writes;
        end += 1;
    }
    ensure!(end > offset, OverBudget);
    let next = (end < plan.cards.len()).then_some(end);
    let saved = apply_cards(
        db,
        plan,
        Some(repertoire),
        Some(ONLINE_WRITE_LIMIT - 2),
        &plan.cards[offset..end],
        next.is_none(),
    )?;
    Ok(match next {
        Some(next) => OpeningBatch::More(next),
        None => OpeningBatch::Finished(saved.id),
    })
}

pub(crate) fn replacement_fits(
    db: &Connection,
    replacement: &opening_replacement::Replacement,
    limit: usize,
) -> Result<bool> {
    let mut writes = replacement.base_writes;
    for (card, publication) in &replacement.publications {
        if writes > limit {
            return Ok(false);
        }
        writes += reply_writes(db, card, *publication, limit - writes)?;
    }
    for card in &replacement.retired {
        if writes > limit {
            return Ok(false);
        }
        writes += queue_store::cancellation_write_cost(db, card, limit - writes)?;
    }
    Ok(writes <= limit)
}

pub(crate) fn retire_reply(db: &Connection, id: &str, before: u64) -> Result<()> {
    let used = (db.total_changes() - before) as usize;
    let left = ONLINE_WRITE_LIMIT.saturating_sub(used);
    ensure!(
        left >= RETIRE_WRITES
            && queue_store::cancellation_write_cost(db, id, left - RETIRE_WRITES)?
                <= left - RETIRE_WRITES,
        opening_replacement::OverBudget
    );
    retire(db, id)
}

fn retire(db: &Connection, id: &str) -> Result<()> {
    opening_catalog::retire_reply(db, id)?;
    queue_store::cancel(db, id)
}

pub(crate) fn apply_replacement(
    db: &Connection,
    repertoire: &str,
    replacement: &opening_replacement::Replacement,
) -> Result<Vec<String>> {
    ensure!(
        replacement_fits(db, replacement, ONLINE_WRITE_LIMIT)?,
        opening_replacement::OverBudget
    );
    ensure!(
        opening_replacement::revision(db, repertoire)? == replacement.line_revision,
        catalog::Stale
    );
    for id in &replacement.archived {
        opening_catalog::archive_line(db, id)?;
    }
    for id in &replacement.retired {
        retire(db, id)?;
    }
    replacement
        .rewritten
        .iter()
        .map(|line| {
            // The replacement's owner checked the aggregate budget across all lines.
            apply_opening(db, line, Some(repertoire), false)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chess,
        db::{Database, interactive::commands},
        writer::Writer,
    };
    use rusqlite::{
        config::DbConfig,
        hooks::{AuthAction, AuthContext, Authorization, TransactionOperation},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    fn count_sql_steps(db: &Connection) -> Arc<AtomicUsize> {
        let steps = Arc::new(AtomicUsize::new(0));
        let probe = steps.clone();
        db.progress_handler(
            100,
            Some(move || {
                probe.fetch_add(100, Ordering::Relaxed);
                false
            }),
        );
        steps
    }

    const CATALOG_TABLES: &[&str] = &[
        "authored_openings",
        "cards",
        "catalog_visible_cards",
        "coverage_revision",
        "current_opening_cards",
        "opening_catalog_head",
        "opening_catalog_line",
        "opening_catalog_publication",
        "opening_catalog_reply",
        "opening_catalog_route_label",
        "opening_catalog_sequence",
        "opening_catalog_study_name",
        "opening_line_label",
        "opening_line_revision",
        "opening_reply_line",
        "openings",
        "published_opening_payloads",
        "repertoire_choices",
    ];

    fn catalog_restore_guard(context: AuthContext<'_>) -> Authorization {
        use AuthAction::{Delete, Function, Insert, Read, Select, Transaction, Update};

        let permitted = match context.accessor {
            None => match context.action {
                Select
                | Function {
                    function_name: "coalesce",
                } => true,
                Transaction {
                    operation: TransactionOperation::Begin | TransactionOperation::Rollback,
                } => true,
                Read { table_name, .. } => CATALOG_TABLES.contains(&table_name),
                Insert {
                    table_name: "cards" | "opening_line_label" | "opening_reply_line" | "openings",
                } => true,
                Update {
                    table_name: "cards",
                    column_name: "opening_retired",
                }
                | Update {
                    table_name: "openings",
                    column_name: "archived",
                }
                | Update {
                    table_name: "opening_catalog_reply",
                    column_name: "context" | "title",
                } => true,
                _ => false,
            },
            Some(
                "authored_openings"
                | "catalog_visible_cards"
                | "current_opening_cards"
                | "published_opening_payloads",
            ) => match context.action {
                Select
                | Function {
                    function_name: "coalesce",
                } => true,
                Read { table_name, .. } => CATALOG_TABLES.contains(&table_name),
                _ => false,
            },
            Some("opening_catalog_study_name") => matches!(
                context.action,
                Select
                    | Function {
                        function_name: "octet_length"
                    }
                    | Read {
                        table_name: "repertoire_choices",
                        column_name: "repertoire_id" | "color" | "example_line",
                    }
            ),
            Some("opening_catalog_choice_insert" | "opening_catalog_choice_rename") => matches!(
                context.action,
                Select
                    | Read {
                        table_name: "repertoire_choices"
                            | "opening_catalog_study_name"
                            | "opening_catalog_head",
                        column_name: "repertoire_id" | "repertoire" | "color" | "label",
                    }
                    | Update {
                        table_name: "opening_catalog_head",
                        column_name: "study_label"
                    }
            ),
            Some(trigger) => {
                let tables: &[&str] = match trigger {
                    "opening_catalog_card_insert"
                    | "opening_line_activate"
                    | "opening_line_archive"
                    | "opening_line_insert"
                    | "opening_repertoire_choice" => CATALOG_TABLES,
                    "opening_catalog_card_restore" | "opening_reply_retirement" => &[
                        "cards",
                        "coverage_revision",
                        "current_opening_cards",
                        "opening_catalog_head",
                        "opening_catalog_reply",
                        "opening_catalog_sequence",
                        "prepared_queue",
                    ],
                    "prepare_card" => &["cards", "prepared_queue"],
                    "daily_available_change" | "daily_available_insert" => {
                        &["daily_clock", "daily_day", "daily_due", "prepared_queue"]
                    }
                    "daily_routes_change" | "daily_routes_insert" => &["daily_clock"],
                    "daily_due_removed" => &["daily_due", "daily_due_size"],
                    "queue_issued_release" | "queue_pending_release" | "queue_work_invalidate" => {
                        &["prepared_queue", "queue_issued", "queue_pending"]
                    }
                    "study_order_clock"
                    | "study_order_due_removed"
                    | "study_order_pending_delete" => {
                        &["daily_clock", "daily_day", "daily_due", "study_order_state"]
                    }
                    _ => return Authorization::Deny,
                };
                match context.action {
                    Select
                    | Function {
                        function_name: "coalesce",
                    } => true,
                    Read { table_name, .. }
                    | Insert { table_name }
                    | Update { table_name, .. }
                    | Delete { table_name } => tables.contains(&table_name),
                    _ => false,
                }
            }
        };
        if permitted {
            Authorization::Allow
        } else {
            Authorization::Deny
        }
    }

    #[tokio::test]
    async fn catalog_restore_has_no_direct_queue_access_and_save_reconciles_exact_work()
    -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("opening-authoring.sqlite3");
        let db = Database::init(&path)?;
        let mut input = catalog::OpeningInput {
            name: "Restorable line".into(),
            color: "white".into(),
            route: chess::Route {
                fen: String::new(),
                moves: vec!["e2e4".into()],
            },
            start_at: 0,
        };
        let plan = catalog::prepare_opening(&input)?;
        let repertoire = apply_opening(&db, &plan, None, true)?;
        let card = plan.cards[0].id(&repertoire);
        db.execute("INSERT INTO learning VALUES(?1,4.0,2.0,100,200)", [&card])?;
        let learning = db::learning_snapshot(&db, &card)?;
        opening_catalog::retire_reply(&db, &card)?;
        db.execute(
            "INSERT INTO opening_next_study_day
             SELECT id,answer_version,'2026-10-10',100 FROM cards WHERE id=?1",
            [&card],
        )?;
        db.execute(
            "INSERT INTO queue_pending
             SELECT card_id,kind,availability_version,0,0,NULL FROM prepared_queue WHERE card_id=?1",
            [&card],
        )?;
        assert!(!queue_store::can_repeat(&db, &card)?);
        input.name = "Restored title".into();
        let plan = catalog::prepare_opening(&input)?;
        db.execute(
            "WITH RECURSIVE old_generation(n) AS (
                 VALUES(1000) UNION ALL SELECT n+1 FROM old_generation WHERE n<10999
             )
             INSERT INTO opening_catalog_reply
             SELECT c.repertoire_id,c.color,n,c.id,c.position_id,0,n,NULL,NULL
             FROM cards c CROSS JOIN old_generation WHERE c.id=?1",
            [&card],
        )?;

        // Isolate explicit SQL from SQLite's implicit parent-key checks.
        // The real Save below uses its own foreign-key-enabled connection.
        let mut restricted = Database::open(&path)?;
        restricted.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, false)?;
        restricted.authorizer(Some(catalog_restore_guard));
        let tx = restricted.transaction_with_behavior(Immediate)?;
        assert!(
            queue_store::cancellation_write_cost(&tx, &card, ONLINE_WRITE_LIMIT).is_err(),
            "The original direct Queue budget probe must be denied"
        );
        assert!(
            tx.execute(
                "UPDATE prepared_queue SET active=0 WHERE card_id=?1",
                [&card]
            )
            .is_err(),
            "A direct Queue projection write must be denied"
        );
        let write = catalog::prepare_opening_write(
            &tx,
            &plan,
            Some(&repertoire),
            Some(ONLINE_WRITE_LIMIT),
            &plan.cards,
            true,
        )?;
        assert!(matches!(
            write.replies[0].publication,
            ReplyPublication::Restored
        ));
        assert!(
            db::withdraw_opening_miss(&tx, &card).is_err(),
            "The original direct Learning write must be denied"
        );
        write.publish_reply(&tx, &write.replies[0])?;
        write.finish(&tx)?;

        // The shipped metadata write is a controlled negative on the same
        // Catalog state and exact one-row effect.
        let old_steps = count_sql_steps(&tx);
        assert_eq!(
            tx.execute(
                "UPDATE opening_catalog_reply AS m SET title=?2,context=?3
             WHERE m.card=?1 AND (m.repertoire,m.color,m.generation)=(
                 SELECT repertoire,color,generation FROM opening_catalog_head
                 WHERE (repertoire,color)=(m.repertoire,m.color)
             ) AND (coalesce(m.title,(SELECT title FROM cards WHERE id=?1)),
                    coalesce(m.context,(SELECT context FROM cards WHERE id=?1))) IS NOT (?2,?3)",
                (&card, "Legacy query negative", &plan.cards[0].context),
            )?,
            1
        );
        assert!(old_steps.load(Ordering::Relaxed) > 100_000);
        tx.rollback()?;
        drop(restricted);

        assert!(db.db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY)?);
        let current_steps = count_sql_steps(&db);
        let writer = Writer::start(db, None)?;
        let saved = commands::save_opening(writer)
            .execute(commands::OpeningSave {
                plan,
                destination: Some(OpeningDestination::Existing {
                    repertoire_id: repertoire.clone(),
                }),
                source: None,
            })
            .await?;
        assert_eq!(saved.repertoire.id, repertoire);
        let steps = current_steps.load(Ordering::Relaxed);
        assert!(
            steps < 20_000,
            "Addressed restore used {steps} SQL VM steps"
        );
        let read = Database::read(&path)?;
        let title: String =
            read.query_row("SELECT title FROM active_cards WHERE id=?1", [&card], |r| {
                r.get(0)
            })?;
        assert_eq!(title, "Restored title");
        assert!(queue_store::can_repeat(&read, &card)?);
        assert!(!db::has_opening_miss(&read, &card)?);
        assert!(!queue_store::has_opening_work(&read, &card)?);
        assert_eq!(db::learning_snapshot(&read, &card)?, learning);
        Ok(())
    }
}
