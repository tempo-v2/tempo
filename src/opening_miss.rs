//! Receipt-first acceptance of explicitly selected opening misses.
use crate::{
    catalog::{self, MissTarget},
    db,
    game_feedback::{self, MissBasis, Pair},
    games, opening_catalog::{self, MissRoute}, opening_learning_store, review,
};
use anyhow::{Context, Result, ensure};
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior::Immediate, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

// Preserve the historical result encoding. The stored kind owns surface checks.
pub(crate) const EXTERNAL_OPENING_MISS_V1_RESULT: &str =
    r#"{"surface":"external_opening_miss_v1"}"#;

pub(crate) fn record_assessment(db: &Connection, card: &str) -> Result<i64> {
    Ok(db.query_row(
        "INSERT INTO attempts(card_id,result,assessment_kind)
         VALUES (?1,?2,'external_opening_miss') RETURNING id",
        params![card, EXTERNAL_OPENING_MISS_V1_RESULT],
        |row| row.get(0),
    )?)
}

const LEGACY_CONTRACT: u8 = 1;
const CONTRACT: u8 = 2;
pub(crate) const WRITE_LIMIT: u64 = 128;
const VM_LIMIT: u64 = 2_000_000;

#[derive(Debug)]
pub enum Rejected {
    Invalid,
    Dataset,
    Conflict,
    TargetChanged,
    AuthoringChanged,
    EligibilityChanged,
    LearningChanged,
    Missing,
}

impl Rejected {
    pub(crate) fn is_code(value: &str) -> bool {
        use Rejected::*;
        [Invalid, Dataset, Conflict, TargetChanged, AuthoringChanged,
            EligibilityChanged, LearningChanged, Missing]
            .iter().any(|reason| reason.code() == value)
    }


    pub fn code(&self) -> &'static str {
        match self {
            Self::Invalid => "invalid_opening_miss",
            Self::Dataset => "stale_dataset",
            Self::Conflict => "idempotency_conflict",
            Self::TargetChanged => "target_changed",
            Self::AuthoringChanged => "authoring_changed",
            Self::EligibilityChanged => "eligibility_changed",
            Self::LearningChanged => "learning_changed",
            Self::Missing => "opening_miss_not_found",
        }
    }
}
impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Invalid => "Invalid opening miss request or unsupported contract version.",
            Self::Dataset => "This request addresses a different Tempo dataset.",
            Self::Conflict => "This request ID is bound to a different payload.",
            Self::TargetChanged => {
                "The exact active opening target changed or is unavailable. Prepare again."
            }
            Self::AuthoringChanged => "The repertoire changed. Prepare the unresolved miss again.",
            Self::EligibilityChanged => "The target's introduction state changed. Prepare again.",
            Self::LearningChanged => "Learning on this target changed. Prepare again.",
            Self::Missing => "No opening miss receipt or priority goal matches that identity.",
        })
    }
}
impl std::error::Error for Rejected {}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Source {
    Manual {
        event_id: String,
    },
    AuthoredBook {
        game_id: String,
        repertoire_id: String,
        ply: usize,
    },
    ArchivedGame {
        game_id: String,
        repertoire_id: String,
        decision_plies: Vec<usize>,
        report_generation: i64,
        comparator_version: i64,
        repertoire_revision: i64,
    },
}

struct Archived<'a> {
    pair: Pair,
    plies: &'a [usize],
    basis: MissBasis,
}

impl Source {
    fn archived(&self) -> Option<Archived<'_>> {
        match self {
            Self::Manual { .. } | Self::AuthoredBook { .. } => None,
            Self::ArchivedGame {
                game_id,
                repertoire_id,
                decision_plies,
                report_generation,
                comparator_version,
                repertoire_revision,
            } => Some(Archived {
                pair: Pair {
                    game: game_id.clone(),
                    repertoire: repertoire_id.clone(),
                },
                plies: decision_plies,
                basis: MissBasis {
                    report_generation: *report_generation,
                    comparator_version: *comparator_version,
                    repertoire_revision: *repertoire_revision,
                },
            }),
        }
    }

    fn validate(&self) -> Result<()> {
        let valid = match self {
            Self::Manual { event_id } => uuid(event_id),
            // Only the book worker can mint this source after validating its evidence.
            Self::AuthoredBook { .. } => false,
            Self::ArchivedGame {
                game_id,
                repertoire_id,
                decision_plies,
                report_generation,
                comparator_version,
                repertoire_revision,
            } => {
                id(game_id)
                    && id(repertoire_id)
                    && !decision_plies.is_empty()
                    && decision_plies.len() <= 512
                    && decision_plies
                        .iter()
                        .all(|&ply| ply < crate::chess::MAX_PLIES)
                    && decision_plies.windows(2).all(|p| p[0] < p[1])
                    && *report_generation >= 0
                    && *comparator_version > 0
                    && *repertoire_revision >= 0
            }
        };
        ensure!(valid, Rejected::Invalid);
        Ok(())
    }

    fn event(&self, dataset: &str, position: &str) -> String {
        match self {
            Self::Manual { event_id } => json!([dataset, "manual", event_id.to_ascii_lowercase()]),
            Self::ArchivedGame {
                game_id,
                repertoire_id,
                ..
            }
            | Self::AuthoredBook {
                game_id,
                repertoire_id,
                ..
            } => json!([dataset, "archived_game", game_id, repertoire_id, position]),
        }
        .to_string()
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Provenance {
    note: Option<String>,
    source_url: Option<String>,
    source_date: Option<String>,
    source_time: Option<String>,
    precision: Option<String>,
    origin: Option<String>,
}

impl Provenance {
    fn validate(&self) -> Result<()> {
        let within = |value: &Option<String>, max| value.as_ref().is_none_or(|s| s.len() <= max);
        ensure!(
            within(&self.note, 1024)
                && within(&self.source_url, 2048)
                && within(&self.source_date, 64)
                && within(&self.source_time, 64)
                && within(&self.precision, 32)
                && within(&self.origin, 64),
            Rejected::Invalid
        );
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preview {
    pub dataset: String,
    pub request_id: String,
    pub source: Source,
    pub card_id: Option<String>,
    pub position_id: Option<String>,
    #[serde(default)]
    pub provenance: Provenance,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum LearningState {
    Introduced,
    Unseen,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LegacyExpected {
    availability_version: i64,
    reply_revision: i64,
    authoring_revision: i64,
    learning_state: LearningState,
    schedule_version: i64,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CurrentExpected {
    reply_epoch: i64,
    reply_revision: i64,
    learning_state: LearningState,
    schedule_version: i64,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(untagged)]
enum Expected {
    Current(CurrentExpected),
    Legacy(LegacyExpected),
}

impl Expected {
    fn contract(&self) -> u8 {
        match self {
            Self::Current(_) => CONTRACT,
            Self::Legacy(_) => LEGACY_CONTRACT,
        }
    }

    fn learning(&self) -> (LearningState, i64) {
        match self {
            Self::Current(expected) => (expected.learning_state, expected.schedule_version),
            Self::Legacy(expected) => (expected.learning_state, expected.schedule_version),
        }
    }

    fn set_schedule_version(&mut self, version: i64) {
        match self {
            Self::Current(expected) => expected.schedule_version = version,
            Self::Legacy(expected) => expected.schedule_version = version,
        }
    }

    fn check_content(&self, db: &Connection, card: &str, actual: &CurrentExpected) -> Result<()> {
        let reply_revision = match self {
            Self::Current(expected) => {
                ensure!(
                    expected.reply_epoch == actual.reply_epoch,
                    Rejected::TargetChanged
                );
                expected.reply_revision
            }
            Self::Legacy(expected) => {
                let original = db
                    .query_row(
                        "SELECT authoring FROM opening_miss_legacy_basis
                     WHERE card=?1 AND epoch=?2 AND availability=?3",
                        (card, actual.reply_epoch, expected.availability_version),
                        |row| row.get::<_, i64>(0),
                    )
                    .optional()?
                    .ok_or(Rejected::TargetChanged)?;
                ensure!(
                    expected.authoring_revision == original,
                    Rejected::AuthoringChanged
                );
                expected.reply_revision
            }
        };
        ensure!(
            actual.reply_revision == reply_revision,
            Rejected::AuthoringChanged
        );
        Ok(())
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    contract_version: u8,
    dataset: String,
    request_id: String,
    source: Source,
    target: MissTarget,
    expected: Expected,
    #[serde(default)]
    provenance: Provenance,
}

#[derive(Deserialize)]
pub struct DatasetQuery {
    pub dataset: String,
}

fn id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128 && !value.chars().any(char::is_control)
}

fn uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, byte)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn check_dataset(db: &Connection, dataset: &str) -> Result<()> {
    ensure!(id(dataset), Rejected::Invalid);
    ensure!(db::dataset(db)? == dataset, Rejected::Dataset);
    Ok(())
}

struct Delivery {
    original: String,
    receipt: Value,
    fingerprint: Option<String>,
}

impl Delivery {
    fn wrap(&self, request: &str, accepted: bool) -> Value {
        let delivery = if accepted {
            "accepted"
        } else if self.original == request {
            "replayed"
        } else {
            "already_processed"
        };
        json!({"delivery":delivery,"request_id":request,"receipt":self.receipt})
    }
}

fn read_delivery(db: &Connection, request: &str) -> Result<Option<Delivery>> {
    let row: Option<(String, String, String)> = db
        .query_row(
            "SELECT r.request, r.receipt, q.fingerprint FROM opening_miss_requests q
         JOIN opening_miss_receipts r ON r.request=q.original WHERE q.request=?1",
            [request],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    row.map(|(original, receipt, fingerprint)| {
        Ok(Delivery {
            original,
            receipt: serde_json::from_str(&receipt)?,
            fingerprint: Some(fingerprint),
        })
    })
    .transpose()
}

fn read_event(db: &Connection, event: &str) -> Result<Option<Delivery>> {
    let row: Option<(String, String)> = db
        .query_row(
            "SELECT request,receipt FROM opening_miss_receipts WHERE event=?1",
            [event],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    row.map(|(original, receipt)| {
        Ok(Delivery {
            original,
            receipt: serde_json::from_str(&receipt)?,
            fingerprint: None,
        })
    })
    .transpose()
}

pub fn receipt(db: &Connection, dataset: &str, request: &str) -> Result<Value> {
    ensure!(uuid(request), Rejected::Invalid);
    check_dataset(db, dataset)?;
    let request = request.to_ascii_lowercase();
    Ok(read_delivery(db, &request)?
        .ok_or(Rejected::Missing)?
        .wrap(&request, false))
}

fn current_expected(db: &Connection, target: &MissTarget) -> Result<CurrentExpected> {
    let reply_epoch =
        opening_catalog::reply_epoch(db, &target.card_id)?.ok_or(Rejected::TargetChanged)?;
    let (introduced, schedule_version) = opening_learning_store::basis(db, &target.card_id)?;
    Ok(CurrentExpected {
        reply_epoch,
        schedule_version,
        reply_revision: catalog::authored_reply_revision(db, &target.repertoire_id)?,
        learning_state: if introduced {
            LearningState::Introduced
        } else {
            LearningState::Unseen
        },
    })
}

fn verified_game(
    db: &Connection,
    source: &Archived<'_>,
    position: &str,
) -> Result<(MissTarget, Value)> {
    let (color, decision) =
        game_feedback::miss_decision(db, &source.pair, source.basis, position, source.plies)?;
    let target = catalog::active_miss_reply(db, &source.pair.repertoire, &color, position)?
        .filter(|t| {
            t.color == color
                && t.expected_uci == decision.expected_uci
                && t.answer_version == decision.answer_version
        })
        .ok_or(Rejected::TargetChanged)?;
    let origin = games::miss_origin(db, &source.pair.game)?;
    Ok((target, json!({"decision":decision,"origin":origin})))
}

#[cfg(test)]
pub fn preview(db: &mut Connection, input: Preview) -> Result<Value> {
    preview_in(&db.transaction()?, input, &[], &|| Ok(()))
}

fn authorize_receipt(db: &Connection, receipt: &Value, withheld: &[String], check: &dyn Fn() -> Result<()>) -> Result<()> {
    let target = &receipt["target"];
    if !withheld.is_empty() {
        ensure!(target.get("position_id").and_then(Value::as_str)
            .is_some_and(|id| !withheld.iter().any(|position| position == id)),
            crate::opening_disclosure::OpeningAnswerWithheld);
        // An authored first departure confirms the earlier played prefix.
        // A manual or per-position comparison has no such implication.
        if let Source::AuthoredBook { game_id, ply, .. } =
            serde_json::from_value(receipt["source"].clone())?
        {
            ensure!(ply < crate::chess::MAX_PLIES
                && games::archived_prefix_visible(db, &game_id, Some(ply + 1), withheld, check)?,
                crate::opening_disclosure::OpeningAnswerWithheld);
        }
    }
    Ok(())
}

pub(crate) fn disclosed_receipt(db: &Connection, dataset: &str, request: &str, withheld: &[String], check: &dyn Fn() -> Result<()>) -> Result<Value> {
    let value = receipt(db, dataset, request)?;
    authorize_receipt(db, &value["receipt"], withheld, check)?;
    Ok(value)
}

pub(crate) fn preview_in(snapshot: &rusqlite::Transaction<'_>, input: Preview, withheld: &[String], check: &dyn Fn() -> Result<()>) -> Result<Value> {
    ensure!(uuid(&input.request_id), Rejected::Invalid);
    input.source.validate()?;
    input.provenance.validate()?;
    check_dataset(snapshot, &input.dataset)?;
    let request_id = input.request_id.to_ascii_lowercase();
    // Preview never binds a request. A known semantic event may be inspected
    // even after its report or card has disappeared.
    let position = input.position_id.as_deref().unwrap_or_default();
    let source = input.source.archived();
    ensure!(
        match source {
            Some(_) => id(position) && input.card_id.is_none(),
            None => input.card_id.as_deref().is_some_and(id) && input.position_id.is_none(),
        },
        Rejected::Invalid
    );
    if let Some(delivery) = read_event(&snapshot, &input.source.event(&input.dataset, position))? {
        authorize_receipt(snapshot, &delivery.receipt, withheld, check)?;
        return Ok(delivery.wrap(&request_id, false));
    }
    let (target, evidence) = match source {
        Some(source) => verified_game(&snapshot, &source, position)?,
        None => (
            catalog::active_miss_target(&snapshot, input.card_id.as_deref().unwrap())?
                .ok_or(Rejected::TargetChanged)?,
            Value::Null,
        ),
    };
    ensure!(!withheld.contains(&target.position_id), crate::opening_disclosure::OpeningAnswerWithheld);
    let expected = current_expected(snapshot, &target)?;
    let planning =
        crate::opening_priority::preview_status(&snapshot, &target.card_id, expected.reply_epoch)
            .unwrap_or(Value::Null);
    let command = Command {
        contract_version: CONTRACT,
        dataset: input.dataset,
        request_id,
        source: input.source,
        target,
        expected: Expected::Current(expected),
        provenance: input.provenance,
    };
    Ok(json!({"delivery":"preview","command":command,"evidence":evidence,"priority":planning}))
}

pub enum Prepared {
    Replay(Value),
    Apply(Box<Apply>),
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Apply {
    command: Command,
    fingerprint: String,
    event: String,
    evidence: Value,
    seen_event: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    forward: Option<Forward>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Forward {
    book: i64,
    route: MissRoute,
}

impl Command {
    pub fn prepare(mut self, db: &mut Connection) -> Result<Prepared> {
        ensure!(
            self.contract_version == self.expected.contract() && uuid(&self.request_id),
            Rejected::Invalid
        );
        self.source.validate()?;
        self.provenance.validate()?;
        ensure!(
            id(&self.target.card_id)
                && id(&self.target.repertoire_id)
                && id(&self.target.position_id)
                && id(&self.target.answer_version)
                && matches!(self.target.color.as_str(), "white" | "black")
                && (4..=5).contains(&self.target.expected_uci.len()),
            Rejected::Invalid
        );
        self.request_id.make_ascii_lowercase();
        if let Source::Manual { event_id } = &mut self.source {
            event_id.make_ascii_lowercase();
        }
        let snapshot = db.transaction()?;
        check_dataset(&snapshot, &self.dataset)?;
        let fingerprint = blake3::hash(&serde_json::to_vec(&self)?)
            .to_hex()
            .to_string();
        if let Some(delivery) = read_delivery(&snapshot, &self.request_id)? {
            ensure!(
                delivery.fingerprint.as_deref() == Some(&fingerprint),
                Rejected::Conflict
            );
            return Ok(Prepared::Replay(delivery.wrap(&self.request_id, false)));
        }
        let event = self.source.event(&self.dataset, &self.target.position_id);
        let seen_event = read_event(&snapshot, &event)?.is_some();
        let evidence = if seen_event {
            Value::Null
        } else if let Some(source) = self.source.archived() {
            let (target, evidence) = verified_game(&snapshot, &source, &self.target.position_id)?;
            ensure!(target == self.target, Rejected::TargetChanged);
            evidence
        } else {
            Value::Null
        };
        Ok(Prepared::Apply(Box::new(Apply {
            command: self,
            fingerprint,
            event,
            evidence,
            seen_event,
            forward: None,
        })))
    }
}

/// Build a delivery from the worker's current authored-book witness. Public
/// commands cannot construct this source via the preview or apply endpoints.
pub(crate) fn prepare_book(
    db: &Connection,
    game_id: String,
    target: MissTarget,
    ply: usize,
    evidence: Value,
) -> Result<(Apply, Option<Value>)> {
    let mut event = [0u8; 16];
    rand::fill(&mut event);
    let hex = event.map(|b| format!("{b:02x}")).concat();
    let request_id = format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    );
    let source = Source::AuthoredBook {
        game_id,
        repertoire_id: target.repertoire_id.clone(),
        ply,
    };
    let command = Command {
        contract_version: CONTRACT,
        dataset: db::dataset(db)?,
        request_id,
        expected: Expected::Current(current_expected(db, &target)?),
        source,
        target,
        provenance: Provenance::default(),
    };
    let event = command
        .source
        .event(&command.dataset, &command.target.position_id);
    let existing = read_event(db, &event)?.map(|delivery| delivery.receipt);
    let seen_event = existing.is_some();
    let fingerprint = blake3::hash(&serde_json::to_vec(&command)?)
        .to_hex()
        .to_string();
    Ok((
        Apply {
            command,
            fingerprint,
            event,
            evidence,
            seen_event,
            forward: None,
        },
        existing,
    ))
}

impl Apply {
    pub(crate) fn forward_book(&self) -> Option<i64> {
        self.forward.as_ref().map(|forward| forward.book)
    }

    pub(crate) fn bind_forward(
        &mut self, book: i64, target: &MissTarget, ply: usize, route: MissRoute,
    ) -> Result<()> {
        ensure!(self.command.target == *target, Rejected::TargetChanged);
        let Source::AuthoredBook { ply: selected, .. } = self.command.source else {
            return Err(Rejected::Invalid.into());
        };
        ensure!(ply == selected, Rejected::TargetChanged);
        self.forward = Some(Forward { book, route });
        Ok(())
    }

    pub(crate) fn finalize_forward(&mut self, db: &Connection) -> Result<()> {
        let Some(forward) = &self.forward else { return Ok(()) };
        if read_delivery(db, &self.command.request_id)?.is_some() || read_event(db, &self.event)?.is_some() {
            return Ok(());
        }
        ensure!(crate::opening_book::game_revision(db)? == forward.book, Rejected::AuthoringChanged);
        let actual = current_expected(db, &self.command.target)?;
        self.command.expected.check_content(db, &self.command.target.card_id, &actual)?;
        self.command.expected = Expected::Current(actual);
        self.fingerprint = blake3::hash(&serde_json::to_vec(&self.command)?).to_hex().to_string();
        Ok(())
    }

    pub(crate) fn book_expectation(&self) -> (&str, i64, bool) {
        let (learning_state, schedule_version) = self.command.expected.learning();
        (
            &self.command.target.card_id,
            schedule_version,
            learning_state == LearningState::Introduced,
        )
    }

    pub(crate) fn set_book_schedule(&mut self, version: i64) -> Result<()> {
        self.command.expected.set_schedule_version(version);
        self.fingerprint = blake3::hash(&serde_json::to_vec(&self.command)?)
            .to_hex()
            .to_string();
        Ok(())
    }
}

pub(crate) struct AcceptanceBudget<'a>(&'a Connection);

impl<'a> AcceptanceBudget<'a> {
    pub(crate) fn start(tx: &'a rusqlite::Transaction<'_>) -> Self {
        Self::with_steps(tx, VM_LIMIT - 1_000)
    }

    fn with_steps(tx: &'a rusqlite::Transaction<'_>, mut remaining: u64) -> Self {
        tx.progress_handler(1, Some(move || {
            remaining = remaining.saturating_sub(1);
            remaining == 0
        }));
        Self(tx)
    }
}

impl Drop for AcceptanceBudget<'_> {
    fn drop(&mut self) {
        // An interrupted statement can invalidate the transaction. Do not
        // leave the budget on the owner's following commit or rollback.
        self.0.progress_handler(0, None::<fn() -> bool>);
    }
}

pub(crate) enum BookEffect {
    AlreadyProcessed,
    Again { schedule_version: Option<i64> },
    IntroductionPriority,
}

pub(crate) struct BookAcceptance {
    pub request: String,
    pub priority: Value,
    pub effect: BookEffect,
}

impl Apply {
    pub fn accept(self, db: &mut Connection) -> Result<Value> {
        self.accept_with_steps(db, VM_LIMIT - 1_000)
    }

    fn accept_with_steps(self, db: &mut Connection, steps: u64) -> Result<Value> {
        let before = db.total_changes();
        let tx = db.transaction_with_behavior(Immediate)?;
        let value = {
            let _budget = AcceptanceBudget::with_steps(&tx, steps);
            let value = self.accept_bounded(&tx, before)?;
            ensure!(tx.total_changes() - before <= WRITE_LIMIT, "opening miss exceeds its write bound");
            value
        };
        tx.commit()?;
        Ok(value)
    }

    /// The Book Miss caller owns the transaction and its acceptance budget.
    /// Return only the receipt facts needed for its addressed checkpoint.
    pub(crate) fn accept_in_transaction(
        self,
        tx: &rusqlite::Transaction<'_>,
        before: u64,
    ) -> Result<BookAcceptance> {
        let mut delivery = self.accept_bounded(tx, before)?;
        let already_processed = delivery["delivery"] == "already_processed";
        let receipt = &mut delivery["receipt"];
        let request = receipt["request_id"].as_str()
            .context("Opening miss receipt has no request ID")?.to_owned();
        let effect = if already_processed {
            BookEffect::AlreadyProcessed
        } else if receipt["learning_effect"] == "again" {
            BookEffect::Again { schedule_version: receipt["rating"]["after"]["schedule_version"].as_i64() }
        } else {
            BookEffect::IntroductionPriority
        };
        let priority = receipt["priority"].take();
        Ok(BookAcceptance { request, priority, effect })
    }

    fn accept_bounded(self, tx: &Connection, before: u64) -> Result<Value> {
        let command = &self.command;
        check_dataset(tx, &command.dataset)?;
        let request = &command.request_id;
        if let Some(delivery) = read_delivery(tx, request)? {
            ensure!(
                delivery.fingerprint.as_deref() == Some(&self.fingerprint),
                Rejected::Conflict
            );
            return Ok(delivery.wrap(request, false));
        }
        if let Some(delivery) = read_event(tx, &self.event)? {
            tx.execute(
                "INSERT INTO opening_miss_requests VALUES (?1,?2,?3)",
                params![request, self.fingerprint, delivery.original],
            )?;
            return Ok(delivery.wrap(request, false));
        }
        // A delivery observed in the read snapshot must survive in this dataset.
        ensure!(!self.seen_event, Rejected::Dataset);
        let target = &command.target;
        ensure!(
            catalog::active_miss_target(tx, &target.card_id)?.as_ref() == Some(target),
            Rejected::TargetChanged
        );
        let actual = current_expected(tx, target)?;
        let expected = &command.expected;
        expected.check_content(tx, &target.card_id, &actual)?;
        if let Some(source) = command.source.archived() {
            ensure!(
                game_feedback::check_miss_basis(tx, &source.pair, source.basis)? == target.color,
                Rejected::TargetChanged
            );
        }
        let (learning_state, schedule_version) = expected.learning();
        ensure!(
            actual.learning_state == learning_state,
            Rejected::EligibilityChanged
        );
        ensure!(
            actual.schedule_version == schedule_version,
            Rejected::LearningChanged
        );
        let introduced = actual.learning_state == LearningState::Introduced;
        let now = Utc::now().timestamp();
        let (assessment, rating, repeat) = if introduced {
            let prior = opening_learning_store::memory(tx, &target.card_id)?;
            let assessment = record_assessment(tx, &target.card_id)?;
            // Keep 12 trigger-inclusive writes for deferral, goal, generation and receipt.
            let repeat = if self.forward.is_some() {
                review::game_opening_again(tx, &target.card_id, now)?;
                Value::Null
            } else {
                serde_json::to_value(review::external_again(
                    tx, &target.card_id, assessment, None, now, before + WRITE_LIMIT - 12,
                )?)?
            };
            let after = opening_learning_store::memory(tx, &target.card_id)?;
            (
                Some(assessment),
                json!({"before":prior,"after":after}),
                repeat,
            )
        } else {
            (None, Value::Null, Value::Null)
        };
        let game_study = self.forward.is_some();
        let (goal, created) = match self.forward {
            Some(forward) => crate::daily_store::game_openings::accept(
                tx, &target.card_id, actual.reply_epoch, &forward.route,
            )?,
            None => crate::opening_priority::join(tx, &target.card_id, actual.reply_epoch)?,
        };
        let mut receipt = json!({
            "request_id":request,"event":serde_json::from_str::<Value>(&self.event)?,
            "dataset":command.dataset,"contract_version":command.contract_version,"accepted_at":now,
            "source":command.source,"target":target,"expected":expected,
            "provenance":command.provenance,"evidence":self.evidence,
            "learning_effect":if introduced { "again" } else { "none_unseen" },
            "assessment_id":assessment,"rating":rating,"repeat":repeat,
            "priority":{"goal_id":goal,"intent":if created { "recorded" } else { "joined_existing" }},
        });
        if game_study {
            receipt["priority"]["mode"] = json!("game_study");
        }
        let body = serde_json::to_string(&receipt)?;
        ensure!(
            body.len() <= 32 * 1024,
            "opening miss receipt exceeds its bound"
        );
        tx.execute(
            "INSERT INTO opening_miss_receipts VALUES (?1,?2,?3,?4,?5)",
            params![request, self.event, assessment, goal, body],
        )?;
        tx.execute(
            "INSERT INTO opening_miss_requests VALUES (?1,?2,?1)",
            params![request, self.fingerprint],
        )?;
        ensure!(
            tx.total_changes() - before <= WRITE_LIMIT,
            "opening miss exceeds its write bound"
        );
        Ok(Delivery {
            original: request.clone(),
            receipt,
            fingerprint: None,
        }
        .wrap(request, true))
    }
}

pub fn status(db: &Connection, dataset: &str, goal: i64) -> Result<Value> {
    let snapshot = db.unchecked_transaction()?;
    check_dataset(&snapshot, dataset)?;
    crate::opening_priority::status(&snapshot, goal)?.ok_or_else(|| Rejected::Missing.into())
}

pub fn cancel(db: &mut Connection, dataset: &str, goal: i64) -> Result<Value> {
    let tx = db.transaction_with_behavior(Immediate)?;
    check_dataset(&tx, dataset)?;
    crate::opening_priority::cancel(&tx, goal)?;
    let reply = crate::opening_priority::status(&tx, goal)?.ok_or(Rejected::Missing)?;
    tx.commit()?;
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chess,
        db::Database,
        learning::{self, Rating},
        queue_store, study, study_store,
    };
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    fn fixture() -> Result<(tempfile::TempDir, Connection, String)> {
        let dir = tempfile::tempdir()?;
        let mut db = Database::init(&dir.path().join("miss.sqlite3"))?;
        catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Queen's gambit".into(),
                color: "white".into(),
                start_at: 0,
                route: chess::Route {
                    fen: chess::fen(&chess::position("")?),
                    moves: ["d2d4", "d7d5", "c2c4"]
                        .into_iter()
                        .map(str::to_owned)
                        .collect(),
                },
            },
            None,
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        let card = db.query_row(
            "SELECT id FROM active_cards WHERE answers='[\"c2c4\"]'",
            [],
            |r| r.get(0),
        )?;
        Ok((dir, db, card))
    }

    fn manual(db: &mut Connection, card: &str, request: usize, event: usize) -> Result<Value> {
        let input = serde_json::from_value(json!({
            "dataset":db::dataset(db)?,"card_id":card,
            "request_id":format!("12345678-1234-1234-1234-{request:012}"),
            "source":{"kind":"manual","event_id":format!("87654321-1234-1234-1234-{event:012}")},
        }))?;
        Ok(preview(db, input)?["command"].clone())
    }

    fn submit(db: &mut Connection, payload: &Value) -> Result<Value> {
        let command: Command = serde_json::from_value(payload.clone())?;
        match command.prepare(db)? {
            Prepared::Replay(v) => Ok(v),
            Prepared::Apply(apply) => apply.accept(db),
        }
    }

    fn count(db: &Connection, table: &str) -> Result<usize> {
        Ok(db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))?)
    }

    #[test]
    fn preview_and_unseen_acceptance_do_not_consult_prepared_queue() -> Result<()> {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::Relaxed},
        };

        let (dir, db, card) = fixture()?;
        drop(db);
        let mut db = Database::init(&dir.path().join("miss.sqlite3"))?;
        db.flush_prepared_statement_cache();
        let forbidden = Arc::new(AtomicUsize::new(0));
        let observed = forbidden.clone();
        db.authorizer(Some(move |event: AuthContext<'_>| match event.action {
            AuthAction::Read {
                table_name: "prepared_queue" | "study_order_entry",
                ..
            } => {
                observed.fetch_add(1, Relaxed);
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }));
        let pending = manual(&mut db, &card, 1, 1)?;
        let receipt = submit(&mut db, &pending)?["receipt"].clone();
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        assert_eq!(forbidden.load(Relaxed), 0);
        assert_eq!(receipt["learning_effect"], "none_unseen");
        assert_eq!(count(&db, "learning")?, 0);
        let goal = receipt["priority"]["goal_id"].as_i64().unwrap();
        let held = manual(&mut db, &card, 2, 2)?;
        let now = Utc::now().timestamp();
        crate::daily_store::prepare_test_day(&mut db, now)?;
        crate::daily_store::prepare_test_day(&mut db, now + 86_400)?;
        let subsequent = manual(&mut db, &card, 3, 3)?;
        assert_eq!(subsequent["expected"], held["expected"]);
        let accepted = submit(&mut db, &held)?;
        assert_eq!(accepted["receipt"]["priority"]["goal_id"], goal);
        assert_eq!(accepted["receipt"]["priority"]["intent"], "joined_existing");
        Ok(())
    }

    #[test]
    fn invalid_retained_miss_metadata_is_unavailable_without_affecting_replay() -> Result<()> {
        let (_dir, mut db, card) = fixture()?;
        let accepted = manual(&mut db, &card, 1, 1)?;
        let receipt = submit(&mut db, &accepted)?["receipt"].clone();
        let pending = manual(&mut db, &card, 2, 2)?;
        let target = catalog::active_miss_target(&db, &card)?.unwrap();
        let fen: String = db.query_row("SELECT fen FROM cards WHERE id=?1", [&card], |r| r.get(0))?;
        let oversized = "x".repeat(1024 * 1024);
        for (column, poisoned, original) in [
            ("answer_version", oversized.as_str(), target.answer_version.as_str()),
            ("position_id", oversized.as_str(), target.position_id.as_str()),
            ("fen", oversized.as_str(), fen.as_str()),
            ("answers", r#"["a1a2"]"#, r#"["c2c4"]"#),
        ] {
            let sql = format!("UPDATE cards SET {column}=?1 WHERE id=?2");
            db.execute(&sql, (poisoned, &card))?;
            db.flush_prepared_statement_cache();
            let before = db.total_changes();
            // The use of an invalid retained fact must reject both Catalog
            // entry points before an external miss can be minted or accepted.
            assert!(matches!(
                manual(&mut db, &card, 3, 3).unwrap_err().downcast_ref(),
                Some(Rejected::TargetChanged)
            ));
            assert!(catalog::active_miss_reply(&db, &target.repertoire_id,
                &target.color, &target.position_id)?.is_none());
            assert!(matches!(
                submit(&mut db, &pending).unwrap_err().downcast_ref(),
                Some(Rejected::TargetChanged)
            ));
            assert_eq!(submit(&mut db, &accepted)?["receipt"], receipt);
            assert_eq!(db.total_changes(), before);
            db.execute(&sql, (original, &card))?;
            assert_eq!(catalog::active_miss_target(&db, &card)?.as_ref(), Some(&target));
        }
        db.execute(
            "UPDATE cards SET answer_version=CAST(zeroblob(1048576)||X'FF' AS TEXT) WHERE id=?1",
            [&card],
        )?;
        let before = db.total_changes();
        assert!(matches!(
            manual(&mut db, &card, 3, 3).unwrap_err().downcast_ref(),
            Some(Rejected::TargetChanged)
        ));
        assert_eq!(submit(&mut db, &accepted)?["receipt"], receipt);
        assert_eq!(db.total_changes(), before);
        Ok(())
    }

    #[test]
    fn oversized_legacy_reply_blocks_only_its_new_miss() -> Result<()> {
        let (dir, mut db, card) = fixture()?;
        let accepted = manual(&mut db, &card, 1, 1)?;
        let receipt = submit(&mut db, &accepted)?["receipt"].clone();
        let pending = manual(&mut db, &card, 2, 2)?;
        let target = catalog::active_miss_target(&db, &card)?.unwrap();
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES('tactic','tactic','Tactic','white',?1,'tactic',json_array('e2e4'))",
            [chess::fen(&chess::position("")?)],
        )?;
        study_store::issue(&db, Some(("tactic", "tactic")))?;
        let tactic = study_store::current(&db)?.unwrap();
        db.execute(
            "UPDATE cards SET answers=printf('%*s',1048576,'')||answers WHERE id=?1",
            [&card],
        )?;
        drop(db);
        let mut db = Database::init(&dir.path().join("miss.sqlite3"))?;
        let writes = db.total_changes();
        assert!(
            catalog::active_miss_reply(
                &db,
                &target.repertoire_id,
                &target.color,
                &target.position_id,
            )?
            .is_none(),
            "the archived-miss lookup accepted the oversized legacy reply"
        );
        assert!(matches!(
            submit(&mut db, &pending).unwrap_err().downcast_ref(),
            Some(Rejected::TargetChanged)
        ));
        assert_eq!(submit(&mut db, &accepted)?["receipt"], receipt);
        assert_eq!(db.total_changes(), writes);
        let result = review::answer(
            &mut db,
            study::AnswerIntentV1 {
                attempt: tactic.attempt,
                dataset: tactic.dataset,
                action: study::AnswerAction::Play("e2e4".into()),
            },
        )?;
        assert_eq!(serde_json::to_value(result)?["rating"], "Good");
        Ok(())
    }

    #[test]
    fn retired_and_restored_reply_or_reset_rejects_an_unaccepted_preview() -> Result<()> {
        let (_dir, mut db, card) = fixture()?;
        let now = Utc::now().timestamp();
        review::record_rating(&db, &card, 100, None, Rating::Good, now)?;
        let learning = manual(&mut db, &card, 1, 1)?;
        db::reset_review(&db, &card)?;
        assert!(matches!(
            submit(&mut db, &learning).unwrap_err().downcast_ref(),
            Some(Rejected::EligibilityChanged)
        ));
        review::record_rating(&db, &card, 101, None, Rating::Good, now)?;
        assert!(matches!(
            submit(&mut db, &learning).unwrap_err().downcast_ref(),
            Some(Rejected::LearningChanged)
        ));

        let content = manual(&mut db, &card, 2, 2)?;
        // Exercise the actual Catalog retirement/restoration triggers with the
        // same card, answer and Learning state across the two incarnations.
        db.execute("UPDATE cards SET opening_retired=1 WHERE id=?1", [&card])?;
        db.execute("UPDATE cards SET opening_retired=0 WHERE id=?1", [&card])?;
        let restored = manual(&mut db, &card, 3, 3)?;
        assert_eq!(restored["target"], content["target"]);
        assert_ne!(
            restored["expected"]["reply_epoch"],
            content["expected"]["reply_epoch"]
        );
        assert!(matches!(
            submit(&mut db, &content).unwrap_err().downcast_ref(),
            Some(Rejected::TargetChanged)
        ));
        Ok(())
    }

    #[test]
    fn schema_78_miss_receipt_and_pending_tokens_survive_authority_migration() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("legacy-miss.sqlite3");
        let db = Database::predecessor(&path, 78)?;
        let repertoire = catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "One move".into(),
                color: "white".into(),
                start_at: 0,
                route: chess::parse_gap_pgn("1. e4 *")?.main,
            },
            None,
        )?;
        let now = Utc::now().timestamp();
        let card: String = db.query_row("SELECT id FROM active_cards", [], |row| row.get(0))?;
        let schedule = learning::schedule(Rating::Good, None, now, crate::learning_store::retention(&db)?)?;
        db::save_review(&db, &card, now, schedule)?;
        let (availability_version, authoring_revision, schedule_version) = db.query_row(
            "SELECT p.availability_version,d.authoring,p.schedule_version
             FROM prepared_queue p CROSS JOIN daily_clock d WHERE p.card_id=?1",
            [&card],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let legacy = |request: usize, event: usize| -> Result<Command> {
            Ok(Command {
                contract_version: LEGACY_CONTRACT,
                dataset: db::dataset(&db)?,
                request_id: format!("12345678-1234-1234-1234-{request:012}"),
                source: serde_json::from_value(json!({
                    "kind":"manual","event_id":format!("87654321-1234-1234-1234-{event:012}")
                }))?,
                target: catalog::active_miss_target(&db, &card)?.unwrap(),
                expected: Expected::Legacy(LegacyExpected {
                    availability_version,
                    reply_revision: catalog::authored_reply_revision(&db, &repertoire)?,
                    authoring_revision,
                    learning_state: LearningState::Introduced,
                    schedule_version,
                }),
                provenance: Provenance::default(),
            })
        };
        let mut accepted = legacy(1, 1)?;
        let Expected::Legacy(expected) = &mut accepted.expected else {
            unreachable!("legacy command fixture");
        };
        expected.learning_state = LearningState::Unseen;
        expected.schedule_version = 0;
        let pending = serde_json::to_value(legacy(2, 2)?)?;
        let request = &accepted.request_id;
        let event = accepted
            .source
            .event(&accepted.dataset, &accepted.target.position_id);
        let fingerprint = blake3::hash(&serde_json::to_vec(&accepted)?)
            .to_hex()
            .to_string();
        let goal: i64 = db.query_row(
            "INSERT INTO opening_priority(target,availability) VALUES(?1,?2) RETURNING id",
            (&card, availability_version),
            |row| row.get(0),
        )?;
        let receipt = json!({
            "request_id": request,
            "event": serde_json::from_str::<Value>(&event)?,
            "dataset": accepted.dataset,
            "contract_version": LEGACY_CONTRACT,
            "accepted_at": now - 1,
            "source": accepted.source,
            "target": accepted.target,
            "expected": accepted.expected,
            "provenance": accepted.provenance,
            "evidence": Value::Null,
            "learning_effect": "none_unseen",
            "assessment_id": Value::Null,
            "rating": Value::Null,
            "repeat": Value::Null,
            "priority": {"goal_id": goal, "intent": "recorded"},
        });
        let original_receipt = serde_json::to_string(&receipt)?;
        db.execute(
            "INSERT INTO opening_miss_receipts(request,event,goal,receipt) VALUES(?1,?2,?3,?4)",
            (request, event, goal, &original_receipt),
        )?;
        db.execute(
            "INSERT INTO opening_miss_requests VALUES(?1,?2,?1)",
            (request, fingerprint),
        )?;
        drop(db);
        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        let writes = db.total_changes();
        let replayed = submit(&mut db, &serde_json::to_value(&accepted)?)?;
        assert_eq!(replayed["delivery"], "replayed");
        assert_eq!(replayed["receipt"], receipt);
        assert_eq!(db.total_changes(), writes);
        let accepted_after_migration = submit(&mut db, &pending)?;
        let accepted_writes = db.total_changes() - writes;
        assert!(accepted_writes <= WRITE_LIMIT);
        eprintln!("Migrated introduced miss acceptance wrote {accepted_writes} rows");
        let new_receipt = &accepted_after_migration["receipt"];
        assert_eq!(new_receipt["contract_version"], LEGACY_CONTRACT);
        assert_eq!(
            new_receipt["rating"]["before"]["schedule_version"],
            schedule_version
        );
        assert_eq!(new_receipt["priority"]["goal_id"], goal);
        let stored: String = db.query_row(
            "SELECT receipt FROM opening_miss_receipts WHERE request=?1",
            [request],
            |row| row.get(0),
        )?;
        assert_eq!(stored, original_receipt);
        Ok(())
    }

    #[test]
    fn exact_unseen_replay_and_semantic_duplicate_survive_real_introduction_and_source_denial()
    -> Result<()> {
        let (_dir, mut db, card) = fixture()?;
        db.authorizer(Some(|ctx: AuthContext| {
            if matches!(
                ctx.action,
                AuthAction::Read {
                    table_name: "games" | "jobs" | "repertoire_feedback" | "mismatches",
                    ..
                }
            ) {
                Authorization::Deny
            } else {
                Authorization::Allow
            }
        }));
        let first = manual(&mut db, &card, 1, 1)?;
        let second = manual(&mut db, &card, 2, 1)?;
        let receipt = submit(&mut db, &first)?["receipt"].clone();
        assert_eq!(receipt["learning_effect"], "none_unseen");
        assert_eq!(count(&db, "learning")?, 0);
        assert_eq!(count(&db, "attempts")?, 0);
        let goal = receipt["priority"]["goal_id"].as_i64().unwrap();
        let dataset = db::dataset(&db)?;
        assert_eq!(status(&db, &dataset, goal)?["state"], "preparing");
        cancel(&mut db, &dataset, goal)?;
        let now = Utc::now().timestamp();
        review::record_rating(&db, &card, 99, None, Rating::Good, now)?;
        let before = db.total_changes();
        let replay = submit(&mut db, &first)?;
        assert_eq!(replay["delivery"], "replayed");
        assert_eq!(replay["receipt"], receipt);
        assert_eq!(db.total_changes(), before);
        let duplicate = submit(&mut db, &second)?;
        assert_eq!(duplicate["delivery"], "already_processed");
        assert_eq!(duplicate["receipt"], receipt);
        let mut changed = second.clone();
        changed["provenance"]["note"] = json!("changed");
        assert!(matches!(
            submit(&mut db, &changed).unwrap_err().downcast_ref(),
            Some(Rejected::Conflict)
        ));
        assert_eq!(status(&db, &dataset, goal)?["state"], "cancelled");
        assert_eq!(count(&db, "opening_miss_receipts")?, 1);
        assert_eq!(count(&db, "attempts")?, 0);
        Ok(())
    }

    #[test]
    fn distinct_again_events_share_pending_opportunity_and_preserve_study() -> Result<()> {
        let (_dir, mut db, card) = fixture()?;
        let now = Utc::now().timestamp();
        review::record_rating(&db, &card, 100, None, Rating::Good, now)?;
        let prior = db::prior_review(&db, &card)?;
        let first = manual(&mut db, &card, 1, 1)?;
        let second = manual(&mut db, &card, 2, 2)?;
        let route = crate::chess::Route {
            fen: crate::chess::fen(&crate::chess::position("")?),
            moves: vec!["d2d4".into()],
        };
        let tactic = crate::catalog::prepare_tactic(crate::catalog::TacticInput {
            name: "Independent tactic",
            route: &route,
            answers: &route.moves,
            source: None,
        })?;
        let tactic = crate::catalog::apply_tactic(&db, &tactic)?;
        study_store::issue(&db, Some((&tactic, "tactic")))?;
        let other = study_store::state(&db)?.expect("issued tactic");
        let active = study_store::state(&db)?;
        let r1 = submit(&mut db, &first)?["receipt"].clone();
        let accepted = r1["accepted_at"].as_i64().unwrap();
        let expected = learning::schedule(Rating::Again, prior, accepted, crate::learning_store::retention(&db)?)?;
        assert!(
            (r1["rating"]["after"]["stability"].as_f64().unwrap() - f64::from(expected.stability))
                .abs()
                < 1e-6
        );
        assert_eq!(r1["rating"]["after"]["due_at"], json!(expected.due_at));
        assert_eq!(r1["repeat"]["kind"], "deferred");
        let obligation = r1["repeat"]["obligation"].clone();
        assert!(matches!(
            submit(&mut db, &second).unwrap_err().downcast_ref(),
            Some(Rejected::LearningChanged)
        ));
        let mut finalized = second.clone();
        finalized["expected"]["schedule_version"] =
            r1["rating"]["after"]["schedule_version"].clone();
        let r2 = submit(&mut db, &finalized)?["receipt"].clone();
        assert_eq!(r2["repeat"]["kind"], "already_pending");
        assert_eq!(r2["repeat"]["obligation"], obligation);
        assert_eq!(r2["priority"]["goal_id"], r1["priority"]["goal_id"]);
        assert_eq!(count(&db, "queue_pending")?, 1);
        assert_eq!(count(&db, "opening_miss_receipts")?, 2);
        assert_eq!(study_store::state(&db)?, active);
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|ctx: AuthContext| match ctx.action {
            AuthAction::Read {
                table_name: "opening_miss_receipts" | "opening_miss_requests",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let dataset = db::dataset(&db)?;
        let external_attempt = r1["assessment_id"].as_i64().unwrap();
        let forged = study::AnswerIntentV1 {
            attempt: external_attempt,
            dataset: dataset.clone(),
            action: study::AnswerAction::Play("c2c4".into()),
        };
        assert!(matches!(
            review::answer(&mut db, forged)
                .err()
                .unwrap()
                .downcast_ref(),
            Some(study::Conflict::ExternalAssessment)
        ));
        let intent = || study::AnswerIntentV1 {
            attempt: other,
            dataset: dataset.clone(),
            action: study::AnswerAction::Play("d2d4".into()),
        };
        let accepted = serde_json::to_value(review::answer(&mut db, intent())?)?;
        assert_eq!(accepted["rating"], "Good");
        let before_replay = db.total_changes();
        assert_eq!(
            serde_json::to_value(review::answer(&mut db, intent())?)?,
            accepted
        );
        assert_eq!(db.total_changes(), before_replay);
        Ok(())
    }

    #[test]
    fn acceptance_is_independent_of_active_study() -> Result<()> {
        let (_dir, mut db, card) = fixture()?;
        let unseen = manual(&mut db, &card, 1, 1)?;
        let now = Utc::now().timestamp();
        review::record_rating(&db, &card, 100, None, Rating::Good, now)?;
        assert!(matches!(
            submit(&mut db, &unseen).unwrap_err().downcast_ref(),
            Some(Rejected::EligibilityChanged)
        ));
        db.execute(
            "UPDATE learning SET due_at=?2 WHERE card_id=?1",
            (&card, now - 86_400),
        )?;
        db.execute(
            "INSERT INTO learning SELECT id,5,3,?1,?2 FROM active_cards WHERE id<>?3",
            (now - 86_400, now + 86_400, &card),
        )?;
        crate::daily_store::prepare_test_day(&mut db, now)?;
        let first = serde_json::to_value(review::next_at(
            &mut db,
            study::Next {
                after: None,
                dataset: None,
            },
            now,
        )?)?;
        let command = |db: &mut Connection, view: &Value, action: Value| {
            review::opening_command_at(
                db,
                serde_json::from_value(json!({
                    "dataset":view["dataset"], "run":view["opening"]["run"],
                    "revision":view["opening"]["revision"], "action":action
                }))?,
                now,
            )
        };
        assert_eq!(first["opening"]["role"], "recall", "{first}");
        let shown = command(&mut db, &first, json!({"kind":"play","movement":"d2d4"}))?;
        let prompt = command(&mut db, &shown["view"], json!({"kind":"advance"}))?;
        assert_eq!(prompt["view"]["opening"]["role"], "scheduled");
        let introduced = manual(&mut db, &card, 2, 1)?;
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|ctx: AuthContext| match ctx.action {
            AuthAction::Read {
                table_name: "study" | "opening_session_current",
                ..
            } => Authorization::Deny,
            // SQLite prepares the outgoing FK checks on the shared assessment key.
            AuthAction::Read {
                table_name: "opening_session_run",
                column_name,
                ..
            } if !matches!(column_name, "attempt" | "assessment") => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let accepted = submit(&mut db, &introduced)?;
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        let obligation = accepted["receipt"]["assessment_id"].as_i64().unwrap();
        assert_eq!(accepted["receipt"]["learning_effect"], "again");

        let answer = json!({"kind":"play","movement":"c2c4"});
        let good = command(&mut db, &prompt["view"], answer.clone())
            .map_err(|err| anyhow::anyhow!("Study answer after accepted miss: {err:#}"))?;
        assert_eq!(good["view"]["opening"]["feedback"]["rating"], "Good");
        assert_eq!(
            db.query_row(
                "SELECT obligation FROM queue_pending WHERE card_id=?1",
                [&card],
                |r| r.get::<_, i64>(0)
            )?,
            obligation
        );
        let before_replay = db.total_changes();
        assert_eq!(command(&mut db, &prompt["view"], answer)?, good);
        assert_eq!(
            submit(&mut db, &introduced)?["receipt"],
            accepted["receipt"]
        );
        assert_eq!(db.total_changes(), before_replay);
        Ok(())
    }

    #[test]
    fn vm_interrupt_rolls_back_and_the_original_request_can_retry() -> Result<()> {
        let (_dir, mut db, card) = fixture()?;
        let now = Utc::now().timestamp();
        review::record_rating(&db, &card, 100, None, Rating::Good, now)?;
        let prior = serde_json::to_value(opening_learning_store::memory(&db, &card)?)?;
        let command = manual(&mut db, &card, 1, 1)?;
        let Prepared::Apply(prepared) =
            serde_json::from_value::<Command>(command.clone())?.prepare(&mut db)?
        else {
            unreachable!("new request")
        };
        let error = prepared.accept_with_steps(&mut db, 60).unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<rusqlite::Error>()
                .and_then(rusqlite::Error::sqlite_error_code),
            Some(rusqlite::ErrorCode::OperationInterrupted)
        );
        assert!(db.is_autocommit());
        assert_eq!(
            serde_json::to_value(opening_learning_store::memory(&db, &card)?)?,
            prior
        );
        assert_eq!(count(&db, "opening_miss_receipts")?, 0);
        assert_eq!(submit(&mut db, &command)?["delivery"], "accepted");
        Ok(())
    }

    #[test]
    fn failure_after_again_rolls_back_the_assessment_repeat_and_goal() -> Result<()> {
        let (_dir, mut db, card) = fixture()?;
        let now = Utc::now().timestamp();
        review::record_rating(&db, &card, 100, None, Rating::Good, now)?;
        let prior = serde_json::to_value(opening_learning_store::memory(&db, &card)?)?;
        let command = manual(&mut db, &card, 1, 1)?;
        db.execute_batch(
            "CREATE TEMP TRIGGER reject_miss BEFORE INSERT ON opening_miss_receipts
            BEGIN SELECT raise(ABORT,'injected receipt write failure'); END;",
        )?;
        assert!(submit(&mut db, &command).is_err());
        assert_eq!(
            serde_json::to_value(opening_learning_store::memory(&db, &card)?)?,
            prior
        );
        for table in [
            "attempts",
            "queue_pending",
            "queue_issued",
            "opening_priority",
            "opening_miss_receipts",
        ] {
            assert_eq!(count(&db, table)?, 0, "{table}");
        }
        db.execute_batch("DROP TRIGGER reject_miss")?;
        assert_eq!(submit(&mut db, &command)?["delivery"], "accepted");
        Ok(())
    }
}
