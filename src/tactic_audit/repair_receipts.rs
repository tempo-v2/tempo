//! Read-only projection of the accepted Capture repair receipts.
use crate::{
    catalog::{self, AuthoredTacticRevision},
    db,
    full_line_store::{self, CardPublication},
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use sha2::{Digest, Sha256};

const MAX_RECEIPT_BYTES: usize = 64 * 1024;

// These fingerprints identify the originals approved for the five historical
// repairs. The archived receipts supply the before and after content.
const CONFIRMED_ORIGINALS: [&str; 5] = [
    "6f74bc8ebbb4aed9aa70dd995d6048748c24eae9e374c25e1f5f600cb7829faa",
    "94564dfd516f949aabdc39c11458e0ec017dd037267be26837413b049bc99018",
    "aa30ba07fb30c1ca393cf398bdeb917e7852f9060a0ff7ebd5b0d7fba2f8b5ac",
    "da00328a0b28f7779c8abfc166aa88ff7a5e322ad09bcb548e204f0ec7a0ef94",
    "f4d072637b5eeb8974dc7c46bf11e687c292c6e7aca89f089a8ff4a5ee2371d7",
];

#[derive(Debug)]
pub(super) struct Invalid;

impl std::fmt::Display for Invalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Repair receipt is over limit or disagrees with its mapping")
    }
}

impl std::error::Error for Invalid {}

#[derive(Deserialize)]
struct AcceptedRepair {
    entry: Entry,
    destination_after: CardBasis,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    old_card: String,
    corrected_card: String,
    #[serde(rename = "incident_attempt")]
    _attempt: i64,
    #[serde(rename = "incident_play")]
    _play: i64,
    old: CardBasis,
    corrected: CardPublication,
    #[serde(rename = "corrected_solver")]
    _solver: String,
    #[serde(rename = "corrected_answers")]
    _answers: Vec<String>,
    #[serde(rename = "destination")]
    _destination: Option<CardBasis>,
    #[serde(rename = "active")]
    _active: Option<ActiveAttempt>,
    #[serde(rename = "queue")]
    _queue: RepairWork,
}

#[derive(Deserialize)]
struct CardBasis {
    content: AuthoredTacticRevision,
    publication: Option<CardPublication>,
    learning: Option<db::LearningSnapshot>,
}

#[derive(Deserialize)]
struct ActiveAttempt {
    #[serde(rename = "attempt")]
    _attempt: i64,
    #[serde(rename = "accepted")]
    _accepted: bool,
    #[serde(rename = "play")]
    _play: Option<i64>,
    #[serde(rename = "step")]
    _step: Option<usize>,
}

#[derive(Deserialize)]
struct RepairWork {
    #[serde(rename = "pending")]
    _pending: Option<PendingWork>,
    #[serde(rename = "issued")]
    _issued: Option<IssuedWork>,
}

#[derive(Deserialize)]
struct PendingWork {
    #[serde(rename = "availability")]
    _availability: i64,
    #[serde(rename = "available_after")]
    _available_after: i64,
    #[serde(rename = "accepted_at")]
    _accepted_at: i64,
    #[serde(rename = "obligation")]
    _obligation: Option<i64>,
}

#[derive(Deserialize)]
struct IssuedWork {
    #[serde(rename = "work")]
    _work: i64,
    #[serde(rename = "availability")]
    _availability: i64,
    #[serde(rename = "schedule")]
    _schedule: i64,
    #[serde(rename = "issued_at")]
    _issued_at: i64,
    #[serde(rename = "obligation", default)]
    _obligation: Option<i64>,
}

pub(super) fn mapping(db: &Connection, card: &str) -> Result<Option<(String, String)>> {
    Ok(db
        .query_row(
            "SELECT old_card,corrected_card FROM captured_tactic_repairs
             WHERE old_card=?1 OR corrected_card=?1 ORDER BY old_card LIMIT 1",
            [card],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

pub(super) fn verifies(db: &Connection, original: &str, corrected: &str) -> Result<bool> {
    let row: Option<(String, Option<String>)> = db
        .query_row(
            "SELECT corrected_card,
                    CASE WHEN length(CAST(receipt AS BLOB))<=?2 THEN receipt END
             FROM captured_tactic_repairs WHERE old_card=?1",
            (original, MAX_RECEIPT_BYTES),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((mapped_card, encoded)) = row else {
        return Ok(false);
    };
    let AcceptedRepair {
        entry,
        destination_after,
    } = serde_json::from_str(encoded.as_deref().ok_or(Invalid)?)?;
    ensure!(
        entry.old_card == original && entry.corrected_card == corrected && mapped_card == corrected,
        Invalid
    );
    let mut fingerprint = Sha256::new();
    fingerprint.update(original.as_bytes());
    fingerprint.update(serde_json::to_vec(&entry.old.content.route)?);
    if !CONFIRMED_ORIGINALS.contains(&format!("{:x}", fingerprint.finalize()).as_str()) {
        return Ok(false);
    }
    // Content damage on either side makes this mapping unverified without
    // preventing the audit from classifying its other rows.
    Ok(matches_retained_content(db, &entry, &destination_after).unwrap_or(false))
}

fn matches_retained_content(db: &Connection, entry: &Entry, saved: &CardBasis) -> Result<bool> {
    let original = entry.old_card.as_str();
    let corrected = entry.corrected_card.as_str();
    let Some(mut old) = catalog::authored_tactic_revision(db, original)? else {
        return Ok(false);
    };
    let Some(mut destination) = catalog::authored_tactic_revision(db, corrected)? else {
        return Ok(false);
    };
    if !old.retired || destination.retired {
        return Ok(false);
    }
    old.retired = false;
    // Ordinary scheduling and capture order can progress on the destination.
    destination.capture_order = saved.content.capture_order;
    Ok(old == entry.old.content
        && full_line_store::card_publication(db, original)? == entry.old.publication
        && db::learning_snapshot(db, original)? == entry.old.learning
        && destination == saved.content
        && full_line_store::card_publication(db, corrected)?.as_ref() == Some(&entry.corrected))
}
