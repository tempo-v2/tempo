//! Compose addressed Catalog, Learning and Queue effects in the caller's transaction.
use crate::{catalog, db, opening_catalog, opening_replacement, queue_store};
use anyhow::{Result, ensure};
use catalog::{
    ONLINE_WRITE_LIMIT, OPENING_LINE_WRITES, OPENING_REPLY_WRITES, OpeningCard, OpeningDestination,
    OpeningPlan, OverBudget, ReplyPublication, SavedOpening,
};
use opening_replacement::{EditRejected as Rejected, RETIRE_WRITES};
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
        ReplyPublication::Restored => 17 + queue_store::cancellation_write_cost(db, card, left)?,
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

#[cfg(test)]
pub(crate) fn save_opening(
    db: &Connection,
    input: &catalog::OpeningInput,
    repertoire: Option<&str>,
) -> Result<String> {
    apply_opening(db, &catalog::prepare_opening(input)?, repertoire, false)
}

#[derive(Clone)]
pub(crate) struct SaveIdentity {
    dataset: String,
    key: String,
    fingerprint: String,
}

#[derive(Debug)]
pub(crate) struct InvalidSave(pub(crate) String);

impl std::fmt::Display for InvalidSave {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for InvalidSave {}

#[derive(serde::Deserialize, serde::Serialize)]
struct SaveReceipt {
    fingerprint: String,
    result: SavedOpening,
}

impl SaveIdentity {
    pub(crate) fn new(
        dataset: &str,
        request: &str,
        opening: &catalog::OpeningInput,
        destination: Option<&OpeningDestination>,
        source: Option<&str>,
    ) -> Result<Self> {
        ensure!(
            !dataset.is_empty()
                && dataset.len() <= 64
                && request.len() == 36
                && request.bytes().enumerate().all(|(index, byte)| {
                    if matches!(index, 8 | 13 | 18 | 23) {
                        byte == b'-'
                    } else {
                        byte.is_ascii_hexdigit()
                    }
                }),
            Rejected::Invalid("Invalid opening save identity.".into())
        );
        let encoded = serde_json::to_string(&(opening, destination, source))?;
        Ok(Self {
            dataset: dataset.to_owned(),
            key: crate::chess::id(&["opening-browser-save-v1", dataset, request]),
            fingerprint: crate::chess::id(&["opening-browser-save-payload-v1", &encoded]),
        })
    }

    pub(crate) fn with_variations(mut self, variations: &[crate::chess::Route]) -> Result<Self> {
        if !variations.is_empty() {
            self.fingerprint = crate::chess::id(&["opening-browser-save-branches-v1", &self.fingerprint, &serde_json::to_string(variations)?]);
        }
        Ok(self)
    }

    pub(crate) fn replay(&self, db: &Connection) -> Result<Option<SavedOpening>> {
        ensure!(db::dataset(db)? == self.dataset, Rejected::OtherDataset);
        let Some(result) = opening_replacement::receipt(db, &self.key)? else {
            return Ok(None);
        };
        let receipt: SaveReceipt = serde_json::from_value(result)?;
        ensure!(
            receipt.fingerprint == self.fingerprint,
            Rejected::Invalid(
                "This save identity was already used for a different opening line.".into()
            )
        );
        Ok(Some(receipt.result))
    }
}

pub(crate) fn apply_in_destination(
    db: &mut Connection,
    plan: &OpeningPlan,
    variations: &[OpeningPlan],
    destination: Option<&OpeningDestination>,
    source: Option<&str>,
    dataset: Option<&str>,
    identity: Option<&SaveIdentity>,
    online_positions: Option<&[String]>,
) -> Result<SavedOpening> {
    let tx = db.transaction_with_behavior(Immediate)?;
    if let Some(dataset) = dataset {
        ensure!(
            db::dataset(&tx)? == dataset,
            Rejected::OtherDataset
        );
    }
    if let Some(identity) = identity
        && let Some(receipt) = identity.replay(&tx)?
    {
        return Ok(receipt);
    }
    if let Some(positions) = online_positions {
        let withheld = crate::study_disclosure::withheld_opening_positions(&tx)?;
        crate::study_disclosure::check_opening_positions(positions, &withheld)?;
    }
    let repertoire = match (destination, source) {
        (Some(OpeningDestination::Existing { repertoire_id }), None) => {
            catalog::existing_repertoire(&tx, repertoire_id, &plan.color).map_err(|error| {
                if error.is::<catalog::MissingRepertoire>() {
                    InvalidSave(error.to_string()).into()
                } else {
                    error
                }
            })?;
            Some(repertoire_id.clone())
        }
        (Some(OpeningDestination::New) | None, None) => None,
        (None, Some(source)) => Some(catalog::branch_repertoire(&tx, source, &plan.color)?),
        (Some(_), Some(_)) => anyhow::bail!("Choose one opening destination."),
    };
    let budget = online_positions.map(|_| ONLINE_WRITE_LIMIT - usize::from(identity.is_some()));
    let before = tx.total_changes();
    let result = apply_line(&tx, plan, repertoire.as_deref(), budget)?;
    for branch in variations {
        let remaining = budget.map(|limit| limit.saturating_sub((tx.total_changes() - before) as usize));
        apply_line(&tx, branch, Some(&result.repertoire.id), remaining)?;
    }
    if let Some(identity) = identity {
        let reply = serde_json::json!({ "fingerprint": identity.fingerprint, "result": result });
        opening_replacement::record_receipt(&tx, &identity.key, &reply)?;
    }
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
    used: usize,
) -> Result<OpeningBatch> {
    ensure!(
        offset < plan.cards.len(),
        "Invalid opening batch checkpoint"
    );
    // Reserve the line, optional repertoire choice, final receipt and checkpoint effects.
    const RESPONSES_PER_TURN: usize =
        (ONLINE_WRITE_LIMIT - OPENING_LINE_WRITES - 1 - 2) / (OPENING_REPLY_WRITES + 1);
    let mut remaining = ONLINE_WRITE_LIMIT - OPENING_LINE_WRITES - 2 - used;
    let mut end = offset;
    for card in plan.cards[offset..].iter().take(RESPONSES_PER_TURN) {
        let writes = 1 + publication_writes(db, &card.id(repertoire), remaining)?;
        if writes > remaining {
            break;
        }
        remaining -= writes;
        end += 1;
    }
    // A restored reply may need more than the space left by this turn's
    // edge writes. Their checkpoint is progress. Retry on a fresh turn.
    if end == offset && used != 0 {
        return Ok(OpeningBatch::More(offset));
    }
    ensure!(end > offset, OverBudget);
    let next = (end < plan.cards.len()).then_some(end);
    let saved = apply_cards(
        db,
        plan,
        Some(repertoire),
        Some(ONLINE_WRITE_LIMIT - 2 - used),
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
    apply_replacement_with_limit(db, repertoire, replacement, ONLINE_WRITE_LIMIT)
}

pub(crate) fn apply_replacement_with_limit(
    db: &Connection,
    repertoire: &str,
    replacement: &opening_replacement::Replacement,
    limit: usize,
) -> Result<Vec<String>> {
    ensure!(
        replacement_fits(db, replacement, limit)?,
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

        if let Some(allowed) = crate::capture_recall::candidate_projection_access(context) {
            return if allowed { Authorization::Allow } else { Authorization::Deny };
        }
        let permitted = match context.accessor {
            None => match context.action {
                Select
                | Function {
                    function_name: "coalesce",
                } => true,
                Transaction {
                    operation: TransactionOperation::Begin | TransactionOperation::Rollback,
                } => true,
                Read {
                    table_name: "opening_drill_path_input",
                    column_name: "id" | "available",
                } => true,
                // Only immutable Catalog references keyed by route identity.
                Read { table_name: "opening_line_edge", column_name: "line" | "generation" | "ply" } => true,
                Insert { table_name: "opening_line_edge" } => true,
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
            Some("opening_drill_path_input") => matches!(
                context.action,
                Select
                    | Function {
                        function_name: "coalesce" | "octet_length",
                    }
                    | Read {
                        table_name: "openings",
                        column_name: "id"
                            | "repertoire_id"
                            | "color"
                            | "canonical_route"
                            | "drill_root"
                            | "drill_path",
                    }
            ),
            Some("opening_line_insert" | "opening_line_activate")
                if matches!(
                    context.action,
                    Read {
                        table_name: "opening_drill_path_input",
                        column_name: "id" | "drill_root" | "drill_path",
                    }
                ) =>
            {
                true
            }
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
            Some(
                "opening_study_branches_new_replies"
                | "opening_study_branches_changed_replies"
                | "opening_study_branches_new_routes"
                | "opening_study_branches_changed_routes",
            ) => matches!(
                context.action,
                Read {
                    table_name: "opening_line_revision" | "coverage_revision",
                    column_name: "revision",
                } | Read {
                    table_name: "opening_study_branch_basis",
                    column_name: "source",
                } | Update {
                    table_name: "opening_study_branch_basis",
                    column_name: "source",
                }
            ),
            Some("book_reply_insert" | "book_reply_delete") => matches!(
                context.action,
                Select
                    | Read {
                        table_name: "opening_catalog_head",
                        column_name: "repertoire" | "color" | "generation",
                    }
                    | Read { table_name: "cards", column_name: "id" | "retired" }
                    | Read {
                        table_name: "opening_catalog_reply",
                        column_name: "repertoire" | "color" | "generation" | "card" | "quarantined",
                    }
                    | Read { table_name: "daily_clock", column_name: "authoring" }
                    | Update { table_name: "daily_clock", column_name: "authoring" }
            ),
            Some("opening_catalog_line_epoch_insert") => matches!(
                context.action,
                Select
                    | Function {
                        function_name: "coalesce",
                    }
                    | Insert {
                        table_name: "opening_catalog_line_epoch",
                    }
                    | Read {
                        table_name: "opening_catalog_head",
                        column_name: "repertoire" | "color" | "generation",
                    }
                    | Read {
                        table_name: "opening_catalog_line",
                        column_name: "repertoire" | "color" | "generation" | "line",
                    }
                    | Read {
                        table_name: "opening_catalog_line_epoch",
                        column_name: "repertoire" | "color" | "generation" | "line" | "epoch",
                    }
                    | Read {
                        table_name: "opening_line_revision",
                        column_name: "repertoire" | "revision",
                    }
            ),
            Some("capture_recall_outstanding") => matches!(
                context.action,
                Select | Read { table_name: "capture_recall", column_name: "card_id" }
            ),
            Some("queue_work_invalidate") if matches!(
                context.action,
                Read { table_name: "capture_recall_outstanding", column_name: "card_id" }
            ) => true,
            Some("queue_pending_reserve") => matches!(
                context.action,
                Read { table_name: "queue_pending" | "prepared_queue", column_name: "card_id" }
                    | Update { table_name: "prepared_queue", column_name: "reserved" }
            ),
            Some("study_order_pending_insert") => matches!(
                context.action,
                Read { table_name: "study_order_state", column_name: "singleton" | "revision" | "basis" | "captured_revision" }
                    | Update { table_name: "study_order_state", column_name: "revision" }
            ),
            Some("opening_edge_archive") => matches!(context.action,
                Select | Read { table_name: "opening_line_edge" | "opening_edge_pending" | "opening_catalog_line", column_name: "line" | "generation" | "color" | "repertoire" }
                | Delete {table_name:"opening_line_edge"}),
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

    #[test]
    fn browser_save_receipt_does_not_restore_a_retired_line() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = crate::db::Database::init(&directory.path().join("authoring.sqlite3"))?;
        let dataset = crate::db::dataset(&db)?;
        let mut input = catalog::OpeningInput {
            name: "New line in browser".into(),
            color: "white".into(),
            route: crate::chess::Route {
                fen: "".into(),
                moves: vec!["e2e4".into()],
            },
            start_at: 0,
        };
        let destination = OpeningDestination::New;
        let request = "88077437-550b-4477-a0db-fb2019850cd1";
        let identity = SaveIdentity::new(&dataset, request, &input, Some(&destination), None)?;
        let plan = catalog::prepare_opening(&input)?;
        db.execute_batch(
            "CREATE TRIGGER fail_browser_receipt BEFORE INSERT ON gap_save_receipt
            BEGIN SELECT RAISE(ABORT, 'injected browser receipt failure'); END;",
        )?;
        assert!(
            apply_in_destination(
                &mut db,
                &plan,
                &[],
                Some(&destination),
                None,
                Some(&dataset),
                Some(&identity),
                Some(&[])
            )
            .is_err()
        );
        let lines: i64 =
            db.query_row("SELECT count(*) FROM authored_openings", [], |r| r.get(0))?;
        assert_eq!(lines, 0);
        db.execute_batch("DROP TRIGGER fail_browser_receipt")?;
        let accepted = apply_in_destination(
            &mut db,
            &plan,
            &[],
            Some(&destination),
            None,
            Some(&dataset),
            Some(&identity),
            Some(&[]),
        )?;
        opening_catalog::archive_line(&db, &accepted.id)?;
        let before = db.total_changes();
        let replayed = apply_in_destination(
            &mut db,
            &plan,
            &[],
            Some(&destination),
            None,
            Some(&dataset),
            Some(&identity),
            Some(&[]),
        )?;
        assert_eq!(accepted.id, replayed.id);
        assert_eq!(db.total_changes(), before);
        let lines: i64 =
            db.query_row("SELECT count(*) FROM authored_openings", [], |r| r.get(0))?;
        assert_eq!(lines, 0);
        // The predecessor path has no receipt. Exercise it on the same
        // archived line to witness the restore the browser retry must avoid.
        let legacy =
            apply_in_destination(&mut db, &plan, &[], Some(&destination), None, None, None, Some(&[]))?;
        assert_eq!(legacy.id, accepted.id);
        let lines: i64 =
            db.query_row("SELECT count(*) FROM authored_openings", [], |r| r.get(0))?;
        assert_eq!(lines, 1);
        input.name = "Changed request".into();
        let changed = SaveIdentity::new(&dataset, request, &input, Some(&destination), None)?;
        assert!(changed.replay(&db).is_err());
        Ok(())
    }

    #[test]
    fn browser_save_commits_all_branches_to_one_repertoire_or_rolls_back() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = crate::db::Database::init(&directory.path().join("branches.sqlite3"))?;
        let dataset = crate::db::dataset(&db)?;
        let make_input = |pgn: &str| -> Result<catalog::OpeningInput> {
            Ok(catalog::OpeningInput { name: "Imported line".into(), color: "white".into(),
                route: crate::chess::parse_gap_pgn(pgn)?.main, start_at: 0 })
        };
        let main = make_input("1. e4 e5 2. Nf3")?;
        let branch = make_input("1. e4 c5 2. Nf3")?;
        let conflicting = make_input("1. e4 e5 2. Bc4")?;
        let destination = OpeningDestination::New;
        let plan = catalog::prepare_opening(&main)?;
        let extra = catalog::prepare_opening(&branch)?;
        let bad = catalog::prepare_opening(&conflicting)?;
        let request = "88077437-550b-4477-a0db-fb2019850cd2";
        let wrong = SaveIdentity::new(&dataset, request, &main, Some(&destination), None)?.with_variations(&[conflicting.route])?;
        assert!(apply_in_destination(&mut db, &plan, &[bad], Some(&destination), None, Some(&dataset), Some(&wrong), Some(&[])).is_err());
        assert_eq!(db.query_row("SELECT count(*) FROM authored_openings", [], |row| row.get::<_, i64>(0))?, 0);
        let identity = SaveIdentity::new(&dataset, request, &main, Some(&destination), None)?.with_variations(&[branch.route])?;
        let accepted = apply_in_destination(&mut db, &plan, &[extra], Some(&destination), None, Some(&dataset), Some(&identity), Some(&[]))?;
        assert_eq!(db.query_row("SELECT count(*) FROM authored_openings WHERE repertoire_id=?1", [&accepted.repertoire.id], |row| row.get::<_, i64>(0))?, 2);
        let before = db.total_changes();
        assert_eq!(identity.replay(&db)?.expect("receipt").id, accepted.id);
        assert_eq!(db.total_changes(), before);
        assert!(wrong.replay(&db).is_err());
        Ok(())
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
            "INSERT INTO queue_pending(card_id,kind,availability,available_after,accepted_at,obligation)
             SELECT card_id,kind,availability_version,0,0,NULL FROM prepared_queue WHERE card_id=?1",
            [&card],
        )?;
        assert!(!queue_store::can_repeat(&db, &card)?);
        let capture = "unrelated-confirmation";
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured)
             VALUES(?1,'tactic',?1,'white',?2,?1,json_array('e2e4'),1)",
            (capture, chess::fen(&chess::position("")?)),
        )?;
        crate::capture_recall::restart(&db, capture, 42)?;
        db.execute("UPDATE cards SET retired=1 WHERE id=?1", [capture])?;
        db.execute("UPDATE cards SET retired=0 WHERE id=?1", [capture])?;
        let capture_work = |db: &Connection| -> Result<(i64, i64, Option<i64>)> {
            Ok(db.query_row(
                "SELECT availability,accepted_at,obligation FROM queue_pending WHERE card_id=?1",
                [capture],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?)
        };
        let retained_capture_work = capture_work(&db)?;
        assert!(crate::capture_recall::waiting(&db, capture)?);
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

        // Reintroduce the predecessor's direct Learning-table dependency
        // through the actual SQLite Queue trigger, then run the addressed
        // Catalog restore under the unchanged ownership guard.
        let trigger: String = db.query_row(
            "SELECT sql FROM sqlite_schema WHERE name='queue_work_invalidate'",
            [], |row| row.get(0),
        )?;
        let legacy = trigger.replace("capture_recall_outstanding", "capture_recall");
        assert_ne!(legacy, trigger);
        db.execute_batch(&format!("DROP TRIGGER queue_work_invalidate; {legacy};"))?;
        {
            let mut restricted = Database::open(&path)?;
            restricted.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, false)?;
            restricted.authorizer(Some(catalog_restore_guard));
            let tx = restricted.transaction_with_behavior(Immediate)?;
            let old_restore = catalog::prepare_opening_write(
                &tx, &plan, Some(&repertoire), Some(ONLINE_WRITE_LIMIT), &plan.cards, true,
            ).and_then(|write| write.publish_reply(&tx, &write.replies[0]));
            let error = old_restore.expect_err("private recall dependency must fail Catalog restore");
            assert!(error.to_string().contains("capture_recall.card_id"), "{error:#}");
            tx.rollback()?;
        }
        db.execute_batch(&format!("DROP TRIGGER queue_work_invalidate; {trigger};"))?;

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
        assert!(
            tx.prepare("SELECT card_id FROM capture_recall").is_err(),
            "Catalog must not read Learning's private confirmation storage"
        );
        assert!(
            tx.prepare("SELECT card_id FROM capture_recall_outstanding").is_err(),
            "Catalog must not query confirmation identities directly"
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
                dataset: None,
                identity: None,
                plan,
                variations: Vec::new(),
                positions: Vec::new(),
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
        assert!(crate::capture_recall::waiting(&read, capture)?);
        assert_eq!(capture_work(&read)?, retained_capture_work);
        Ok(())
    }
}
