//! Read-only projection of the accepted Capture repair receipts.
use crate::{
    catalog::{self, AuthoredTacticRevision},
    chess, db,
    full_line_store::{self, CardPublication},
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use sha2::{Digest, Sha256};

const MAX_RECEIPT_BYTES: usize = 64 * 1024;

// These fingerprints bind the five historical approvals to their addressed
// source and destination routes and incident identities.
const CONFIRMED_REPAIRS: [&str; 5] = [
    "37341975ed89a77b51ec65fc2747d0d5cdedcaa1a0e65c68df24c86fbb43b4c8",
    "1d3307c464c0b7fa00c222e8a97e64534ffda46b7135998e80b4ef988d95fcdc",
    "06c24123cc109f8cf6a59728c3dd043dd17ddff215e0bb90b94a289581dcb350",
    "d1d0d5aff185b4ee61d391cad4eed1fe36a0ba7093d2f8dc0c4538a43b87c26f",
    "02eab20647f1f71d15e175dcfabf1b02b81457fc961eb0da6dc007e9a6266118",
];

#[derive(Debug)]
pub(super) struct Invalid;

impl std::fmt::Display for Invalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Repair receipt or mapping is unreadable, over limit, or inconsistent")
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
    incident_attempt: i64,
    incident_play: i64,
    old: CardBasis,
    corrected: CardPublication,
    corrected_solver: String,
    corrected_answers: Vec<String>,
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
    let row: Option<(Option<String>, Option<String>)> = db
        .query_row(
            "SELECT CASE WHEN octet_length(old_card)<=64 THEN old_card END,
                    CASE WHEN octet_length(corrected_card)<=64 THEN corrected_card END
             FROM captured_tactic_repairs
             WHERE old_card=?1 OR corrected_card=?1 ORDER BY old_card LIMIT 1",
            [card],
            |row| {
                Ok((
                    row.get_ref(0)?.as_str().ok().map(str::to_owned),
                    row.get_ref(1)?.as_str().ok().map(str::to_owned),
                ))
            },
        )
        .optional()?;
    row.map(|(old, corrected)| Ok((old.ok_or(Invalid)?, corrected.ok_or(Invalid)?)))
        .transpose()
}

pub(super) fn verifies(db: &Connection, original: &str, corrected: &str) -> Result<bool> {
    let row: Option<(bool, Option<String>)> = db
        .query_row(
            "SELECT corrected_card=?2,
                    CASE WHEN octet_length(receipt)<=?3 THEN receipt END
             FROM captured_tactic_repairs WHERE old_card=?1",
            (original, corrected, MAX_RECEIPT_BYTES),
            |row| {
                Ok((
                    row.get(0)?,
                    row.get_ref(1)?.as_str().ok().map(str::to_owned),
                ))
            },
        )
        .optional()?;
    let Some((mapping_matches, encoded)) = row else {
        return Ok(false);
    };
    let AcceptedRepair {
        entry,
        destination_after,
    } = serde_json::from_str(encoded.as_deref().ok_or(Invalid)?)?;
    ensure!(
        entry.old_card == original && entry.corrected_card == corrected && mapping_matches,
        Invalid
    );
    let facts = (
        original,
        &entry.old.content.route,
        corrected,
        &entry.corrected.route,
        entry.incident_attempt,
        entry.incident_play,
    );
    let fingerprint = format!("{:x}", Sha256::digest(serde_json::to_vec(&facts)?));
    if !CONFIRMED_REPAIRS.contains(&fingerprint.as_str())
        || destination_after.publication.as_ref() != Some(&entry.corrected)
        || destination_after.content.color != entry.corrected_solver
        || destination_after.content.answers != entry.corrected_answers
    {
        return Ok(false);
    }
    // Content damage on either side makes this mapping unverified without
    // preventing the audit from classifying its other rows.
    Ok(matches_retained_content(db, &entry, &destination_after).unwrap_or(false))
}

fn matches_retained_content(db: &Connection, entry: &Entry, saved: &CardBasis) -> Result<bool> {
    let original = entry.old_card.as_str();
    let corrected = entry.corrected_card.as_str();
    let Some(original_publication) = entry.old.publication.as_ref() else {
        return Ok(false);
    };
    let original_route = &entry.old.content.route;
    let corrected_route = &entry.corrected.route;
    if !super::matches_capture_publication(original, original_route, original_publication)
        || !super::matches_capture_publication(corrected, corrected_route, &entry.corrected)
        || !matches_approved_content(original, original_route, &entry.old.content)?
        || !matches_approved_content(corrected, corrected_route, &saved.content)?
    {
        return Ok(false);
    }
    let Some(mut old) = catalog::authored_tactic_audit_revision(db, original)? else {
        return Ok(false);
    };
    let Some(mut destination) = catalog::authored_tactic_audit_revision(db, corrected)? else {
        return Ok(false);
    };
    if !old.retired || destination.retired {
        return Ok(false);
    }
    old.retired = false;
    // Ordinary scheduling and capture order can progress on the destination.
    destination.capture_order = saved.content.capture_order;
    Ok(old == entry.old.content
        && full_line_store::audit_card_publication(db, original)?.as_ref()
            == Some(original_publication)
        && db::learning_snapshot(db, original)? == entry.old.learning
        && destination == saved.content
        && full_line_store::audit_card_publication(db, corrected)?.as_ref()
            == Some(&entry.corrected))
}

fn matches_approved_content(
    card: &str,
    route: &chess::Route,
    saved: &AuthoredTacticRevision,
) -> Result<bool> {
    if chess::validate_solver_route(route.clone())? != *route {
        return Ok(false);
    }
    let plan = catalog::prepare_tactic(catalog::TacticInput {
        name: "Audit",
        route,
        answers: &saved.answers,
        source: None,
    })?;
    Ok(plan.id() == card && plan.matches_authored(saved)?)
}
