use crate::{
    chess::{self, Route},
    scanner::AuthoredReply,
};
use anyhow::{Context, Result, ensure};
use pgn_reader::shakmaty::{Chess, Color, Position};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

// Canonical UCI for one saved route is bounded before crossing a read boundary.
pub(crate) const MAX_PUBLISHED_ROUTE_BYTES: usize = 32 * 1024;
pub(crate) const MAX_PUBLISHED_ROUTE_SCAN: usize = 2_000;

#[derive(Debug)]
pub struct Stale;
impl std::fmt::Display for Stale {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The repertoire changed. Rescan and preview again.")
    }
}
impl std::error::Error for Stale {}

#[derive(Debug)]
pub(crate) struct RouteUnavailable;
impl std::fmt::Display for RouteUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The published opening route is unavailable.")
    }
}
impl std::error::Error for RouteUnavailable {}

#[derive(Debug, Deserialize, Serialize)]
pub struct OpeningInput {
    pub name: String,
    pub color: String,
    pub route: Route,
    #[serde(default)]
    pub start_at: usize,
}

#[derive(Serialize)]
pub struct Opening {
    pub dataset: String,
    pub revision: i64,
    pub id: String,
    pub repertoire_id: String,
    pub repertoire_example: String,
    pub name: String,
    pub color: String,
    pub route: Route,
    pub start_at: usize,
}

#[derive(Serialize)]
pub struct Tactic {
    pub id: String,
    pub name: String,
    pub route: Route,
    pub source_game: Option<String>,
    pub source_ply: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
}

const MAX_NAME_CHARS: usize = 160;
pub(crate) const MAX_NAME_BYTES: usize = MAX_NAME_CHARS * 4;

pub fn name(value: &str) -> Result<&str> {
    let value = value.trim();
    ensure!(
        !value.is_empty() && value.chars().count() <= MAX_NAME_CHARS,
        "enter a name of 1–160 characters"
    );
    Ok(value)
}

#[cfg(test)]
pub fn openings(db: &Connection, after: &str) -> Result<Vec<Opening>> {
    opening_page(db, after, None)
}

pub fn repertoire_lines(
    db: &Connection,
    id: &str,
    color: &str,
    after: &str,
) -> Result<Vec<Opening>> {
    opening_page(db, after, Some((id, color)))
}

pub(crate) fn repertoire_line_route(
    db: &Connection,
    repertoire: &str,
    color: &str,
    id: &str,
) -> Result<Option<Route>> {
    let stored: Option<Option<String>> = db
        .query_row(
            "SELECT CASE WHEN octet_length(route)<=?4 THEN route END
             FROM authored_openings WHERE repertoire_id=?1 AND color=?2 AND id=?3",
            (repertoire, color, id, OPENING_PAGE_BYTES),
            |row| row.get(0),
        )
        .optional()?;
    stored
        .map(|route| Ok(serde_json::from_str(&route.ok_or(RouteUnavailable)?)?))
        .transpose()
}

// Share the former page allocation across the addressed routes. A long
// line may consume more of the page without making its siblings unreadable.
const OPENING_PAGE_BYTES: usize = 100 * MAX_PUBLISHED_ROUTE_BYTES;
fn opening_page(
    db: &Connection,
    after: &str,
    repertoire: Option<(&str, &str)>,
) -> Result<Vec<Opening>> {
    let scope = if repertoire.is_some() {
        " AND o.repertoire_id=?2 AND o.color=?3"
    } else {
        ""
    };
    let mut q = db.prepare_cached(&format!(
        "SELECT o.id,o.repertoire_id,r.example_line,o.name,o.color,
                CASE WHEN octet_length(o.route)<={OPENING_PAGE_BYTES} THEN o.route END,o.start_at,
                coalesce((SELECT revision FROM opening_line_revision WHERE repertoire=o.repertoire_id),0),(SELECT dataset FROM metadata)
         FROM authored_openings o CROSS JOIN repertoire_choices r
         ON r.repertoire_id=o.repertoire_id AND r.color=o.color
         WHERE o.id>?1{scope} ORDER BY o.id LIMIT 100",
    ))?;
    let parameters = match &repertoire {
        Some((id, color)) => &[after, id, color][..],
        None => &[after][..],
    };
    let rows = q.query_map(rusqlite::params_from_iter(parameters), |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get(4)?,
            r.get::<_, Option<String>>(5)?,
            r.get(6)?,
            r.get(7)?,
            r.get(8)?,
        ))
    })?;
    let mut remaining = OPENING_PAGE_BYTES;
    rows.map(|r| {
        let (
            id,
            repertoire_id,
            repertoire_example,
            name,
            color,
            route,
            start_at,
            revision,
            dataset,
        ) = r?;
        let route = route.ok_or(RouteUnavailable)?;
        remaining = remaining.checked_sub(route.len()).ok_or(RouteUnavailable)?;
        Ok(Opening {
            dataset,
            revision,
            id,
            repertoire_id,
            repertoire_example,
            name,
            color,
            route: serde_json::from_str(&route)?,
            start_at,
        })
    })
    .collect()
}

#[derive(Serialize)]
pub struct Repertoire {
    pub id: String,
    pub example_line: String,
    pub color: String,
    pub name_revision: i64,
}

pub(crate) enum RepertoireSelection {
    All { after: String, after_color: String },
    LearnerColor { after: String, color: Color },
}

pub(crate) fn repertoire_page(
    db: &Connection,
    selection: RepertoireSelection,
) -> Result<Vec<Repertoire>> {
    match selection {
        RepertoireSelection::All { after, after_color } => repertoires(db, &after, &after_color),
        RepertoireSelection::LearnerColor { after, color } => {
            let mut choices = repertoires_for_color(db, chess::color_name(color), &after)?;
            choices.truncate(REPERTOIRE_PAGE);
            Ok(choices)
        }
    }
}

fn repertoires(db: &Connection, after: &str, color: &str) -> Result<Vec<Repertoire>> {
    let mut q = db.prepare(
        "SELECT repertoire_id,example_line,color,name_revision FROM repertoire_choices
        WHERE (repertoire_id,color) > (?1,?2) ORDER BY repertoire_id,color LIMIT 50",
    )?;
    Ok(q.query_map((after, color), |r| {
        Ok(Repertoire {
            id: r.get(0)?,
            example_line: r.get(1)?,
            color: r.get(2)?,
            name_revision: r.get(3)?,
        })
    })?
    .collect::<rusqlite::Result<_>>()?)
}

pub fn repertoire(db: &Connection, id: &str, color: &str) -> Result<Option<Repertoire>> {
    Ok(db
        .query_row(
            "SELECT example_line,name_revision FROM repertoire_choices WHERE repertoire_id=?1 AND color=?2",
            (id, color),
            |row| {
                Ok(Repertoire {
                    id: id.into(),
                    color: color.into(),
                    example_line: row.get(0)?,
                    name_revision: row.get(1)?,
                })
            },
        )
        .optional()?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenameRepertoire {
    pub dataset: String,
    pub request: String,
    pub revision: i64,
    pub name: String,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RenameResult {
    Saved { name: String, revision: i64 },
    Changed { name: String, revision: i64 },
    Invalid,
    Unavailable,
}

pub(crate) fn rename_repertoire_in(
    tx: &Connection,
    (id, color, input): (String, String, RenameRepertoire),
) -> Result<RenameResult> {
    ensure!(
        !tx.is_autocommit(),
        "Rename requires an application transaction"
    );
    let Ok(name) = name(&input.name) else {
        return Ok(RenameResult::Invalid);
    };
    if input.request.len() != 32 || !input.request.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Ok(RenameResult::Invalid);
    }
    if crate::db::dataset(tx)? != input.dataset {
        return Ok(RenameResult::Unavailable);
    }
    let receipt: Option<(String, String, String, i64)> = tx.query_row(
        "SELECT repertoire_id,color,name,revision FROM repertoire_name_receipts WHERE request=?1",
        [&input.request],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).optional()?;
    if let Some((saved_id, saved_color, saved_name, revision)) = receipt {
        if saved_id != id
            || saved_color != color
            || saved_name != name
            || revision - 1 != input.revision
        {
            return Ok(RenameResult::Invalid);
        }
        return Ok(RenameResult::Saved {
            name: saved_name,
            revision,
        });
    }
    let Some(current) = repertoire(tx, &id, &color)? else {
        return Ok(RenameResult::Unavailable);
    };
    if current.name_revision != input.revision {
        return Ok(RenameResult::Changed {
            name: current.example_line,
            revision: current.name_revision,
        });
    }
    let revision = current.name_revision + 1;
    tx.execute(
        "UPDATE repertoire_choices SET example_line=?3,name_revision=?4 WHERE repertoire_id=?1 AND color=?2",
        (&id, &color, name, revision),
    )?;
    tx.execute(
        "INSERT INTO repertoire_name_receipts(request,repertoire_id,color,name,revision) VALUES(?1,?2,?3,?4,?5)",
        (&input.request, &id, &color, name, revision),
    )?;
    Ok(RenameResult::Saved {
        name: name.into(),
        revision,
    })
}

const STUDY_REPERTOIRE_LABEL: &str =
    "SELECT example_line FROM repertoire_choices INDEXED BY study_repertoire_label
     WHERE repertoire_id=?1 AND color=?2 AND octet_length(repertoire_id)<=256
       AND color IN ('black','white') AND octet_length(example_line)<=4096";

pub(crate) fn repertoire_label(db: &Connection, id: &str, color: &str) -> Result<Option<String>> {
    if id.len() > 256 || !matches!(color, "white" | "black") {
        return Ok(None);
    }
    // The partial covering index admits only bounded records. The raw
    // primary-tree seek can load an oversized neighboring row on comparison.
    Ok(db
        .query_row(STUDY_REPERTOIRE_LABEL, (id, color), |row| {
            row.get::<_, String>(0)
        })
        .optional()?
        .filter(|label| !label.trim().is_empty()))
}

/// Address only current visibility. The general Catalog view also projects
/// titles and route payloads, which cannot gate availability or acceptance.
pub(crate) fn study_available(db: &Connection, card: &str) -> Result<bool> {
    let Some((kind, quarantined)) = db
        .prepare_cached("SELECT kind,quarantined FROM cards WHERE id=?1 AND retired=0")?
        .query_row([card], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
        })
        .optional()?
    else {
        return Ok(false);
    };
    if kind == "tactic" {
        return Ok(!quarantined);
    }
    Ok(db.prepare_cached(
        "SELECT EXISTS(
           SELECT 1 FROM cards c
           CROSS JOIN opening_catalog_head h ON (h.repertoire,h.color)=(coalesce(c.repertoire_id,''),c.color)
           CROSS JOIN opening_catalog_reply m ON (m.repertoire,m.color,m.generation,m.card)=(h.repertoire,h.color,h.generation,c.id)
           WHERE c.id=?1 AND m.quarantined=0
         )",
    )?.query_row([card], |row| row.get(0))?)
}

pub(crate) fn tactic_title(db: &Connection, card: &str) -> Result<Option<String>> {
    const MAX_TITLE_BYTES: usize = 4096;
    Ok(db
        .query_row(
            "SELECT title FROM cards WHERE id=?1 AND kind='tactic'
             AND octet_length(title) BETWEEN 1 AND ?2",
            (card, MAX_TITLE_BYTES),
            |row| {
                Ok(row
                    .get_ref(0)?
                    .as_str()
                    .ok()
                    .filter(|title| !title.trim().is_empty())
                    .map(str::to_owned))
            },
        )
        .optional()?
        .flatten())
}

pub const REPERTOIRE_PAGE: usize = 50;

/// One indexed page of authored repertoire addresses plus a lookahead.
/// Fail on oversized addresses rather than omitting an ambiguity witness.
pub(crate) fn repertoire_ids_for_color(db: &Connection, color: &str) -> Result<Vec<String>> {
    let mut query = db.prepare_cached(
        "SELECT CASE WHEN octet_length(repertoire_id)<=256 THEN repertoire_id END
         FROM repertoire_choices INDEXED BY repertoire_choices_color
         WHERE color=?1 AND repertoire_id>'' ORDER BY repertoire_id LIMIT ?2",
    )?;
    Ok(query.query_map((color, REPERTOIRE_PAGE + 1), |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// One bounded, color-filtered page, with a lookahead for availability.
pub fn repertoires_for_color(db: &Connection, color: &str, after: &str) -> Result<Vec<Repertoire>> {
    let mut q = db.prepare_cached(
        "SELECT repertoire_id,example_line,name_revision FROM repertoire_choices
         WHERE color=?1 AND repertoire_id>?2 ORDER BY repertoire_id LIMIT ?3",
    )?;
    Ok(q.query_map((color, after, REPERTOIRE_PAGE + 1), |r| {
        Ok(Repertoire {
            id: r.get(0)?,
            example_line: r.get(1)?,
            color: color.to_owned(),
            name_revision: r.get(2)?,
        })
    })?
    .collect::<rusqlite::Result<_>>()?)
}

pub fn next_repertoire(db: &Connection, color: &str, after: &str) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT repertoire_id FROM repertoire_choices
         WHERE color=?1 AND repertoire_id>?2 ORDER BY repertoire_id LIMIT 1",
            (color, after),
            |r| r.get(0),
        )
        .optional()?)
}

pub(crate) fn next_bounded_repertoire(
    db: &Connection,
    color: &str,
    after: &str,
    address_bytes: usize,
) -> Result<Option<String>> {
    Ok(db
        .prepare_cached(
            "SELECT repertoire_id FROM repertoire_choices
         WHERE color=?1 AND repertoire_id>?2 AND octet_length(repertoire_id)<=?3
         ORDER BY repertoire_id LIMIT 1",
        )?
        .query_row((color, after, address_bytes), |row| row.get(0))
        .optional()?)
}

/// Check for a same-side repertoire omitted by a bounded picker. Read one
/// indexed address beyond the number of distinct scopes already admitted.
pub(crate) fn has_unlisted_coverage_repertoire(
    db: &Connection,
    color: &str,
    admitted: usize,
) -> Result<bool> {
    Ok(db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM repertoire_choices INDEXED BY repertoire_choices_color
         WHERE color=?1 LIMIT 1 OFFSET ?2)",
        )?
        .query_row((color, admitted), |row| row.get(0))?)
}

/// Bounded published replies for an offline Coverage traversal. At each
/// position the active publication takes precedence over retained holds.
fn record_coverage_reply<T>(
    replies: &mut std::collections::BTreeMap<String, T>,
    position: String,
    quarantined: bool,
    reply: T,
) {
    if quarantined {
        replies.entry(position).or_insert(reply);
    } else {
        replies.insert(position, reply);
    }
}

#[derive(Serialize)]
pub(crate) struct CoverageForecastReply {
    id: String,
    pub(crate) fen: String,
    pub(crate) answers: Vec<String>,
    pub(crate) quarantined: bool,
}

/// One effective reply per canonical position in the addressed publication.
pub(crate) fn coverage_forecast_replies(
    db: &Connection,
    repertoire: &str,
    color: &str,
    check: &dyn Fn() -> Result<()>,
) -> Result<impl Iterator<Item = CoverageForecastReply> + use<>> {
    const LIMIT: usize = 100_000;
    let mut statement = db.prepare(
        "SELECT r.position,r.quarantined,r.card,
                CASE WHEN octet_length(c.fen)<=128 THEN c.fen END,
                CASE WHEN r.quarantined=0 AND octet_length(c.answers)<=32 THEN c.answers END
         FROM opening_catalog_head h
         CROSS JOIN opening_catalog_reply r
           ON (r.repertoire,r.color,r.generation)=(h.repertoire,h.color,h.generation)
         CROSS JOIN cards c ON c.id=r.card
         WHERE (h.repertoire,h.color)=(?1,?2) LIMIT ?3",
    )?;
    let mut rows = statement.query((repertoire, color, LIMIT + 1))?;
    let mut replies = std::collections::BTreeMap::new();
    for checked in 0..=LIMIT {
        let Some(row) = rows.next()? else { break };
        check()?;
        ensure!(checked < LIMIT, crate::optional_read::Unavailable);
        let quarantined = row.get(1)?;
        let answers = row.get_ref(4)?.as_str_or_null()?
            .map(serde_json::from_str).transpose()?.unwrap_or_default();
        let reply = CoverageForecastReply {
            id: row.get(2)?,
            fen: row.get(3)?,
            answers,
            quarantined,
        };
        record_coverage_reply(&mut replies, row.get(0)?, quarantined, reply);
    }
    Ok(replies.into_values())
}

pub struct CurrentOpeningReply {
    pub id: String,
    pub version: String,
    pub quarantined: bool,
    pub answers: String,
}

/// Return the current reply, including an unresolved reply when no active one exists.
pub fn current_opening_reply(
    db: &Connection,
    repertoire: &str,
    position: &str,
) -> Result<Option<CurrentOpeningReply>> {
    let mut query = db.prepare_cached(
        "SELECT id,answer_version,quarantined,answers FROM current_opening_cards
         WHERE repertoire_id=?1 AND position_id=?2
         ORDER BY quarantined LIMIT 1",
    )?;
    Ok(query
        .query_row((repertoire, position), |row| {
            Ok(CurrentOpeningReply {
                id: row.get(0)?,
                version: row.get(1)?,
                quarantined: row.get(2)?,
                answers: row.get(3)?,
            })
        })
        .optional()?)
}

pub struct AuthoredReplyPosition {
    pub fen: String,
    pub movement: String,
    pub version: String,
}

/// The published, unheld move at one exact position in a base repertoire.
pub(crate) fn coverage_reply_move(
    db: &Connection,
    repertoire: &str,
    color: &str,
    position: &str,
) -> Result<Option<String>> {
    let answers: Option<Option<String>> = db
        .prepare_cached(
            "SELECT CASE WHEN octet_length(answers)<=32 THEN answers END
             FROM active_opening_position WHERE (repertoire_id,color,position_id)=(?1,?2,?3)",
        )?
        .query_row((repertoire, color, position), |row| row.get(0))
        .optional()?;
    answers
        .map(|answers| {
            let [movement] = serde_json::from_str::<[String; 1]>(
                &answers.context("Invalid published reply size")?,
            )?;
            Ok(movement)
        })
        .transpose()
}

/// The unambiguous authored reply at one canonical position.
pub fn authored_reply_position(
    db: &Connection,
    repertoire: &str,
    color: &str,
    position: &str,
) -> Result<Option<AuthoredReplyPosition>> {
    let row: Option<(String, String, String)> = db
        .query_row(
            "SELECT fen,answers,answer_version FROM current_opening_cards
         WHERE repertoire_id=?1 AND position_id=?2 AND color=?3 AND quarantined=0",
            (repertoire, position, color),
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    row.map(|(fen, answers, version)| {
        let [movement] = serde_json::from_str::<[String; 1]>(&answers)?;
        Ok(AuthoredReplyPosition {
            fen,
            movement,
            version,
        })
    })
    .transpose()
}

/// A published reply address accepted by the guarded line editor.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OpeningReplyTarget {
    pub card: String,
    pub version: String,
}

pub(crate) fn opening_comparison_target(
    db: &Connection,
    scope: (&str, &str),
    position: &str,
    expected_answer: Option<&str>,
) -> Result<Option<OpeningReplyTarget>> {
    let row: Option<(String, i64, String)> = db.query_row(
        "SELECT c.id,r.epoch,c.answer_version FROM opening_catalog_head h
         CROSS JOIN opening_catalog_reply r INDEXED BY opening_catalog_reply_position
         ON (r.repertoire,r.color,r.generation)=(h.repertoire,h.color,h.generation)
         CROSS JOIN cards c ON c.id=r.card
         WHERE (h.repertoire,h.color,r.position)=(?1,?2,?3) AND r.quarantined=0 AND r.repertoire<>''",
        (scope.0, scope.1, position),
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional()?;
    Ok(row.filter(|(_, _, answer)| expected_answer.is_none_or(|value| value == answer))
        .map(|(card, epoch, answer)| OpeningReplyTarget {
            card, version: crate::card_revision::opening_version(epoch, &answer),
        }))
}

pub(crate) fn opening_comparison_reply(
    db: &Connection,
    target: &OpeningReplyTarget,
) -> Result<Option<AuthoredReplyPosition>> {
    let row: Option<(String, String, String, i64)> = db.query_row(
        "SELECT c.fen,c.answers,c.answer_version,r.epoch FROM cards c
         CROSS JOIN opening_catalog_head h ON (h.repertoire,h.color)=(c.repertoire_id,c.color)
         CROSS JOIN opening_catalog_reply r
         ON (r.repertoire,r.color,r.generation,r.card)=(h.repertoire,h.color,h.generation,c.id)
         WHERE c.id=?1 AND c.kind='opening' AND r.quarantined=0",
        [&target.card],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).optional()?;
    row.filter(|(_, _, answer, epoch)| crate::card_revision::opening_version(*epoch, answer) == target.version)
        .map(|(fen, answers, version, _)| {
            let [movement] = serde_json::from_str(&answers)?;
            Ok(AuthoredReplyPosition { fen, movement, version })
        }).transpose()
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct MissTarget {
    pub card_id: String,
    pub repertoire_id: String,
    pub color: String,
    pub position_id: String,
    pub expected_uci: String,
    pub answer_version: String,
}

const MAX_MISS_ID_BYTES: usize = 128;
const MAX_MISS_ANSWER_BYTES: usize = 1024;
const MAX_MISS_FEN_BYTES: usize = 256;
const ACTIVE_MISS_TARGET_SQL: &str =
    "SELECT repertoire_id,color,position_id,answers,answer_version,fen FROM active_cards
     WHERE id=?1 AND kind='opening' AND octet_length(answers)<=?2
       AND octet_length(repertoire_id) BETWEEN 1 AND ?3
       AND octet_length(position_id) BETWEEN 1 AND ?3
       AND octet_length(answer_version) BETWEEN 1 AND ?3
       AND octet_length(color)=5 AND color IN ('white','black')
       AND octet_length(fen)<=?4";

fn valid_miss_identity(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_MISS_ID_BYTES && !value.chars().any(char::is_control)
}

impl MissTarget {
    pub(crate) fn valid_retained_values(&self) -> bool {
        [&self.card_id, &self.repertoire_id, &self.answer_version]
            .into_iter().all(|value| valid_miss_identity(value))
            && matches!(self.color.as_str(), "white" | "black")
            && chess::is_position_id(&self.position_id)
            && chess::is_standard_uci(&self.expected_uci)
    }
}

pub fn active_miss_target(db: &Connection, id: &str) -> Result<Option<MissTarget>> {
    // Keep retained facts out of the result row until their byte lengths are checked.
    // A miss uses exactly one canonical reply legal at the addressed Catalog position.
    if !valid_miss_identity(id) {
        return Ok(None);
    }
    let row = db
        .query_row(
            ACTIVE_MISS_TARGET_SQL,
            params![id, MAX_MISS_ANSWER_BYTES, MAX_MISS_ID_BYTES, MAX_MISS_FEN_BYTES],
            |r| {
                let decode = || {
                    let text = |i| r.get_ref(i).ok()?.as_str().ok().map(str::to_owned);
                    Some((text(0)?, text(1)?, text(2)?, text(3)?, text(4)?, text(5)?))
                };
                Ok(decode())
            },
        )
        .optional()?
        .flatten();
    let Some((repertoire_id, color, position_id, answers, answer_version, fen)) = row else {
        return Ok(None);
    };
    if ![&repertoire_id, &position_id, &answer_version].into_iter().all(|value| valid_miss_identity(value)) {
        return Ok(None);
    }
    let Ok([expected_uci]) = serde_json::from_str::<[String; 1]>(&answers) else {
        return Ok(None);
    };
    let Ok(board) = chess::position(&fen) else {
        return Ok(None);
    };
    let Ok(movement) = chess::parse_move(&board, &expected_uci) else {
        return Ok(None);
    };
    if chess::uci(movement) != expected_uci
        || chess::color_name(board.turn()) != color
        || chess::position_id(&board) != position_id
    {
        return Ok(None);
    }
    Ok(Some(MissTarget {
        card_id: id.to_owned(),
        repertoire_id,
        color,
        position_id,
        expected_uci,
        answer_version,
    }))
}

pub fn active_miss_reply(
    db: &Connection,
    repertoire: &str,
    color: &str,
    position: &str,
) -> Result<Option<MissTarget>> {
    if !valid_miss_identity(repertoire)
        || !valid_miss_identity(position)
        || !matches!(color, "white" | "black")
    {
        return Ok(None);
    }
    let card: Option<String> = db
        .query_row(
            "SELECT id FROM active_opening_position
             WHERE (repertoire_id,color,position_id)=(?1,?2,?3)
               AND octet_length(id) BETWEEN 1 AND ?4",
            params![repertoire, color, position, MAX_MISS_ID_BYTES],
            |row| Ok(row.get_ref(0)?.as_str().ok().map(str::to_owned)),
        )
        .optional()?
        .flatten();
    match card {
        Some(card) => Ok(active_miss_target(db, &card)?.filter(|target| {
            target.repertoire_id == repertoire && target.color == color && target.position_id == position
        })),
        None => Ok(None),
    }
}

#[cfg(test)]
#[test]
fn active_miss_sql_does_not_emit_oversized_metadata() -> Result<()> {
    use rusqlite::types::ValueRef;
    let root = tempfile::tempdir()?;
    let db = crate::db::Database::init(&root.path().join("miss-column-bytes.sqlite3"))?;
    save_opening(
        &db,
        &OpeningInput {
            name: "Addressed reply".into(),
            color: "white".into(),
            start_at: 0,
            route: chess::parse_gap_pgn("1. e4 *")?.main,
        },
        None,
    )?;
    let card: String = db.query_row("SELECT id FROM active_cards", [], |row| row.get(0))?;
    let emitted = || -> Result<Option<usize>> {
        let mut stmt = db.prepare(ACTIVE_MISS_TARGET_SQL)?;
        let mut rows = stmt.query(params![
            &card, MAX_MISS_ANSWER_BYTES, MAX_MISS_ID_BYTES, MAX_MISS_FEN_BYTES,
        ])?;
        Ok(match rows.next()? {
            Some(row) => match row.get_ref(4)? {
                ValueRef::Text(raw) => Some(raw.len()),
                _ => anyhow::bail!("Catalog should emit the addressed version as text"),
            },
            None => None,
        })
    };
    assert!(emitted()?.is_some_and(|bytes| (1..=MAX_MISS_ID_BYTES).contains(&bytes)));
    db.execute(
        "UPDATE cards SET answer_version=printf('%*s',1048576,'x') WHERE id=?1",
        [&card],
    )?;
    assert_eq!(emitted()?, None, "SQLite emitted an oversized reply version before decoding");
    Ok(())
}

/// The route recorded when this reply was created. Its current authorship
/// must be established separately.
pub fn recorded_opening_context(db: &Connection, id: &str) -> Result<Option<Route>> {
    let text: Option<String> = db.query_row(
        "SELECT context FROM cards WHERE id=?1 AND kind='opening'",
        [id],
        |row| row.get(0),
    )?;
    Ok(text.and_then(|source| serde_json::from_str(&source).ok()))
}

pub struct ReplyContexts {
    pub routes: std::collections::BTreeMap<String, Route>,
    pub limited: bool,
}

/// Current authored routes for the requested reply versions in this repertoire.
/// A missing route is conclusive only when the bounded search was exhausted.
#[cfg(test)]
pub fn reply_contexts(
    db: &Connection,
    repertoire: &str,
    color: &str,
    wanted: std::collections::BTreeMap<String, String>,
) -> Result<ReplyContexts> {
    reply_contexts_until(db, repertoire, color, wanted, &|| Ok(()))
}

pub fn reply_contexts_until(
    db: &Connection,
    repertoire: &str,
    color: &str,
    mut wanted: std::collections::BTreeMap<String, String>,
    check: &dyn Fn() -> Result<()>,
) -> Result<ReplyContexts> {
    let mut found = ReplyContexts {
        routes: std::collections::BTreeMap::new(),
        limited: false,
    };
    if wanted.is_empty() {
        return Ok(found);
    }
    let mut query = db.prepare(
        "SELECT CASE WHEN octet_length(route)<=?4 THEN route END,start_at FROM active_opening_routes
         WHERE repertoire_id=?1 AND color=?2 ORDER BY id LIMIT ?3",
    )?;
    let mut rows = query.query((repertoire, color, MAX_PUBLISHED_ROUTE_SCAN + 1, MAX_PUBLISHED_ROUTE_BYTES))?;
    let mut moves_left = 100_000usize;
    let mut checked = 0;
    while let Some(row) = rows.next()? {
        check()?;
        if checked == MAX_PUBLISHED_ROUTE_SCAN {
            found.limited = true;
            break;
        }
        checked += 1;
        let Some(route) = row.get::<_, Option<String>>(0)? else {
            found.limited = true;
            continue;
        };
        let route: Route = serde_json::from_str(&route)?;
        let start_at: usize = row.get(1)?;
        let Some(remaining) = moves_left.checked_sub(route.moves.len()) else {
            found.limited = true;
            break;
        };
        moves_left = remaining;
        let mut board = chess::position(&route.fen)?;
        for (ply, played) in route.moves.iter().enumerate() {
            check()?;
            let movement = chess::parse_move(&board, played)?;
            if ply >= start_at && chess::color_name(board.turn()) == color {
                let position = chess::position_id(&board);
                if wanted.get(&position).is_some_and(|version| {
                    version == &chess::id(&["answer-v1", &chess::uci(movement)])
                }) {
                    wanted.remove(&position);
                    found.routes.insert(
                        position,
                        Route {
                            fen: route.fen.clone(),
                            moves: route.moves[..ply].to_vec(),
                        },
                    );
                    if wanted.is_empty() {
                        return Ok(found);
                    }
                }
            }
            board.play_unchecked(movement);
        }
    }
    Ok(found)
}

pub fn game_review_revision(db: &Connection, repertoire: &str, color: &str) -> Result<i64> {
    existing_repertoire(db, repertoire, color)?;
    Ok(db.query_row(
        "SELECT coalesce((SELECT revision FROM opening_line_revision WHERE repertoire=?1),0)",
        [repertoire],
        |row| row.get(0),
    )?)
}

/// Visit the current canonical lines of one selected repertoire.
/// False means the scan could not cover the whole repertoire within its bounds.
pub fn visit_authored_routes(
    db: &Connection,
    repertoire: &str,
    color: &str,
    stopped: &dyn Fn() -> bool,
    mut visit: impl FnMut(Route) -> Result<()>,
) -> Result<bool> {
    visit_bounded_routes(db, repertoire, color, stopped, false, |_, route, _| {
        visit(route)
    })
}

/// Visit published line identities alongside their canonical paths. A linked
/// continuation must bind a correction to the exact retained base line.
pub(crate) fn visit_named_authored_routes(
    db: &Connection,
    repertoire: &str,
    color: &str,
    stopped: &dyn Fn() -> bool,
    visit: impl FnMut(&str, Route, usize) -> Result<()>,
) -> Result<bool> {
    visit_bounded_routes(db, repertoire, color, stopped, true, visit)
}

/// Visit canonical lines with the first ply authored in the selected repertoire.
pub(crate) fn visit_game_pattern_routes(
    db: &Connection,
    repertoire: &str,
    color: &str,
    stopped: &dyn Fn() -> bool,
    mut visit: impl FnMut(Route, usize) -> Result<()>,
) -> Result<bool> {
    visit_named_authored_routes(db, repertoire, color, stopped, |_, route, start| visit(route, start))
}

fn visit_bounded_routes(
    db: &Connection,
    repertoire: &str,
    color: &str,
    stopped: &dyn Fn() -> bool,
    with_authored_start: bool,
    mut visit: impl FnMut(&str, Route, usize) -> Result<()>,
) -> Result<bool> {
    let start_at = if with_authored_start {
        "o.start_at"
    } else {
        "0"
    };
    let mut bytes_left = 4 * 1024 * 1024usize;
    let mut query = db.prepare(&format!(
        "SELECT CASE WHEN octet_length(o.canonical_route)<={bytes_left}
                    THEN o.canonical_route END,{start_at},m.line
         FROM opening_catalog_head h CROSS JOIN opening_catalog_line m
         ON (m.repertoire,m.color,m.generation)=(h.repertoire,h.color,h.generation)
         CROSS JOIN openings o ON o.id=m.line
         WHERE (h.repertoire,h.color)=(?1,?2) ORDER BY m.line LIMIT ?3",
    ))?;
    let mut rows = query.query((repertoire, color, MAX_PUBLISHED_ROUTE_SCAN + 1))?;
    let mut moves_left = 100_000usize;
    for line in 0..=MAX_PUBLISHED_ROUTE_SCAN {
        let Some(row) = rows.next()? else {
            return Ok(true);
        };
        let Ok(route) = row.get_ref(0)?.as_str() else {
            return Ok(false);
        };
        if stopped() || line == MAX_PUBLISHED_ROUTE_SCAN || route.len() > bytes_left {
            return Ok(false);
        }
        bytes_left -= route.len();
        let route: Route = serde_json::from_str(route)?;
        let Some(remaining) = moves_left.checked_sub(route.moves.len()) else {
            return Ok(false);
        };
        moves_left = remaining;
        visit(row.get_ref(2)?.as_str()?, route, row.get(1)?)?;
    }
    Ok(false)
}

/// Check the current scope's Catalog-owned path index for unavailable routes.
pub(crate) fn published_scope_is_incomplete(
    db: &Connection,
    repertoire: &str,
    color: &str,
) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM opening_catalog_head h
            CROSS JOIN opening_catalog_line m INDEXED BY opening_catalog_drill
              ON (m.repertoire,m.color,m.generation)=(h.repertoire,h.color,h.generation)
            WHERE (h.repertoire,h.color)=(?1,?2) AND m.drill_root IS NULL
        )",
        (repertoire, color),
        |row| row.get(0),
    )?)
}

/// Proof that a currently published line authors this exact prefix. Resume
/// the cursor only on the captured Catalog basis.
pub(crate) struct PrefixWitness {
    repertoire: String,
    color: String,
    root: String,
    ply: usize,
    upper: String,
    after: (String, String),
}

impl PrefixWitness {
    pub(crate) fn new(
        repertoire: &str,
        color: &str,
        root: &str,
        prefix: &[String],
    ) -> Result<Option<Self>> {
        let Some(ply) = prefix.len().checked_sub(1) else {
            return Ok(None);
        };
        let mut lower = serde_json::to_string(prefix)?;
        lower.pop();
        Ok(Some(Self {
            repertoire: repertoire.to_owned(),
            color: color.to_owned(),
            root: root.to_owned(),
            ply,
            upper: format!("{lower}~"),
            after: (lower, String::new()),
        }))
    }

    /// A settled proof is true or false. A full page without a witness
    /// leaves the result unsettled and advances the exact path cursor.
    fn page(&mut self, db: &Connection) -> Result<Option<bool>> {
        self.match_page(db, true)
    }

    fn match_page(&mut self, db: &Connection, authored: bool) -> Result<Option<bool>> {
        const WITNESSES: usize = 128;
        let mut stmt = db.prepare_cached(
            "SELECT m.drill_path,m.line,o.start_at<=?6
             FROM opening_catalog_head h
             CROSS JOIN opening_catalog_line m INDEXED BY opening_catalog_drill
               ON (m.repertoire,m.color,m.generation)=(h.repertoire,h.color,h.generation)
             CROSS JOIN openings o ON o.id=m.line
             WHERE (h.repertoire,h.color,m.drill_root)=(?1,?2,?3)
               AND (m.drill_path,m.line)>(?4,?7) AND m.drill_path<?5
             ORDER BY m.drill_path,m.line LIMIT ?8",
        )?;
        let mut rows = stmt.query(params![
            self.repertoire, self.color, self.root, self.after.0, self.upper,
            self.ply, self.after.1, WITNESSES + 1,
        ])?;
        let mut next = None;
        for index in 0..=WITNESSES {
            let Some(row) = rows.next()? else {
                return Ok(Some(false));
            };
            if row.get::<_, bool>(2)? == authored {
                return Ok(Some(true));
            }
            if index == WITNESSES - 1 {
                next = Some((row.get(0)?, row.get(1)?));
            }
        }
        self.after = next.expect("full witness page");
        Ok(None)
    }

    pub(crate) async fn resume(
        &mut self,
        db: &Connection,
        stopped: &impl AsyncFn() -> bool,
    ) -> Result<Option<bool>> {
        while !stopped().await {
            if let Some(proved) = self.page(db)? {
                return Ok(Some(proved));
            }
        }
        Ok(None)
    }
}

/// Resolve the same exact prefix with a single interactive page.
pub(crate) fn published_authorizes_prefix(
    db: &Connection,
    repertoire: &str,
    color: &str,
    root: &str,
    prefix: &[String],
) -> Result<bool> {
    let Some(mut witness) = PrefixWitness::new(repertoire, color, root, prefix)? else {
        return Ok(false);
    };
    witness.page(db)?.ok_or_else(|| RouteUnavailable.into())
}

/// Verify that the final edge of this exact published path is setup history,
/// before the saved start. This does not authorize a learner answer.
pub(crate) fn published_setup_prefix(
    db: &Connection,
    repertoire: &str,
    color: &str,
    root: &str,
    prefix: &[String],
) -> Result<bool> {
    let Some(mut witness) = PrefixWitness::new(repertoire, color, root, prefix)? else {
        return Ok(false);
    };
    witness.match_page(db, false)?.ok_or_else(|| RouteUnavailable.into())
}

pub fn authored_reply_revision(c: &Connection, rep: &str) -> Result<i64> {
    Ok(c.query_row(
        "SELECT COALESCE((SELECT revision FROM coverage_revision WHERE repertoire=?1),0)",
        [rep],
        |r| r.get(0),
    )?)
}

#[derive(Debug)]
pub struct MissingRepertoire;

impl std::fmt::Display for MissingRepertoire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The selected repertoire is unavailable for this practice color.")
    }
}

impl std::error::Error for MissingRepertoire {}

pub fn existing_repertoire(db: &Connection, id: &str, color: &str) -> Result<()> {
    ensure!(
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM repertoire_choices WHERE repertoire_id=?1 AND color=?2)",
            params![id, color],
            |row| row.get::<_, bool>(0),
        )?,
        MissingRepertoire
    );
    Ok(())
}

#[derive(Debug)]
pub struct OpeningConflict {
    message: String,
    pub replies: Option<ConflictingReplies>,
}

#[derive(Debug, Serialize)]
pub struct ConflictingReplies {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) branch: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) other_branch: Option<usize>,
    saved: String,
    proposed: String,
}

impl std::fmt::Display for OpeningConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for OpeningConflict {}

pub fn branch_repertoire(db: &Connection, source: &str, color: &str) -> Result<String> {
    let (repertoire, saved_color): (String, String) = db
        .query_row(
            "SELECT a.repertoire_id,a.color FROM openings o
             CROSS JOIN active_opening_routes a ON a.id=coalesce(o.alias_of,o.id)
               AND a.repertoire_id=o.repertoire_id AND a.color=o.color
             WHERE o.id=?1 AND (o.alias_of IS NULL OR o.archived=0)",
            [source],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .context("The opening you branched from is no longer available.")?;
    ensure!(
        color == saved_color,
        "Use the source opening's practice color when branching."
    );
    Ok(repertoire)
}

#[derive(Debug)]
pub struct OverBudget;
impl std::fmt::Display for OverBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This save exceeds the online row budget. Use tempo import-content.")
    }
}
impl std::error::Error for OverBudget {}

pub const ONLINE_WRITE_LIMIT: usize = 128;
// Reply, catalog membership, prepared membership, availability stamp, and revisions.
pub const OPENING_REPLY_WRITES: usize = 8;
// Route payload, catalog membership and incarnation, line and daily revisions, and a restored label.
pub const OPENING_LINE_WRITES: usize = 7;

pub fn check_opening_write_budget(db: &Connection, before: u64) -> Result<()> {
    ensure!(
        db.total_changes() - before <= ONLINE_WRITE_LIMIT as u64,
        OverBudget
    );
    Ok(())
}

pub struct OpeningPlan {
    pub(crate) edges: crate::opening_edges::Edges,
    pub color: String,
    pub(super) name: String,
    fen: String,
    moves: String,
    route: String,
    line_key: String,
    start_at: usize,
    pub(crate) cards: Vec<OpeningCard>,
}

#[derive(Clone)]
pub(crate) struct OpeningCard {
    ply: std::num::NonZeroU32,
    pub(crate) position: String,
    pub(crate) version: String,
    pub(crate) fen: String,
    pub(crate) answers: String,
    context: std::sync::Arc<Route>,
    prefix_len: usize,
}

impl OpeningCard {
    // Keep one canonical move list per line. Only materialize the prefix
    // when a caller actually needs it, never every prefix at preparation.
    pub(crate) fn context_json(&self) -> Result<String> {
        #[derive(serde::Serialize)]
        struct Prefix<'a> { fen: &'a str, moves: &'a [String] }
        Ok(serde_json::to_string(&Prefix {
            fen: &self.context.fen,
            moves: &self.context.moves[..self.prefix_len],
        })?)
    }
}

fn reply_san(fen: &str, answers: &str) -> Option<String> {
    let [movement]: [String; 1] = serde_json::from_str(answers).ok()?;
    let board = chess::position(fen).ok()?;
    let movement = chess::parse_move(&board, &movement).ok()?;
    Some(pgn_reader::SanPlus::from_move(board, movement).to_string())
}

pub(crate) fn imported_conflict(card: &OpeningCard, answers: &str, branch: usize, other: usize) -> OpeningConflict {
    let mut replies = conflicting_replies(card, answers);
    if let Some(pair) = &mut replies {
        pair.branch = Some(branch);
        pair.other_branch = Some(other);
    }
    OpeningConflict {
        message: format!("Branches {} and {} propose different replies at move {}. Choose a branch to keep.", other+1, branch+1, card.ply),
        replies,
    }
}

fn conflicting_replies(card: &OpeningCard, saved: &str) -> Option<ConflictingReplies> {
    Some(ConflictingReplies {
        branch: None, other_branch: None,
        saved: reply_san(&card.fen, saved)?,
        proposed: reply_san(&card.fen, &card.answers)?,
    })
}

fn canonical_opening_route(
    input: &Route,
    start_at: usize,
    mut visit: impl FnMut(&Chess, usize, &Route, &str) -> Result<()>,
) -> Result<Route> {
    ensure!(
        start_at < input.moves.len(),
        "enter a continuation"
    );
    let mut board = chess::position(&input.fen)?;
    let mut route = Route {
        fen: chess::fen(&board),
        moves: Vec::with_capacity(input.moves.len()),
    };
    for (ply, played) in input.moves.iter().enumerate() {
        let movement = chess::parse_move(&board, played)?;
        let normalized = chess::uci(movement);
        visit(&board, ply, &route, &normalized)?;
        route.moves.push(normalized);
        board.play_unchecked(movement);
    }
    Ok(route)
}

fn opening_line_key(color: &str, route: &str, start_at: usize) -> String {
    chess::id(&["authored-opening-v2", color, route, &start_at.to_string()])
}

fn visit_opening_replies(
    route: &Route,
    start_at: usize,
    color: &str,
    mut trace: Option<&mut Vec<String>>,
    mut visit: impl FnMut(&Chess, &Route, &str, String, String) -> Result<()>,
) -> Result<Route> {
    canonical_opening_route(route, start_at, |board, ply, prefix, movement| {
        let practices_move = ply >= start_at && chess::color_name(board.turn()) == color;
        let position = (practices_move || trace.is_some()).then(|| chess::position_id(board));
        if let (Some(trace), Some(position)) = (trace.as_deref_mut(), position.as_ref()) {
            trace.push(position.clone());
        }
        if practices_move {
            visit(
                board,
                prefix,
                movement,
                position.expect("practice move position"),
                chess::id(&["answer-v1", movement]),
            )?;
        }
        Ok(())
    })
}

pub fn prepare_opening(input: &OpeningInput) -> Result<OpeningPlan> {
    prepare_opening_until(input, &|| false)
}

pub(crate) fn prepare_opening_until(
    input: &OpeningInput,
    stopped: &dyn Fn() -> bool,
) -> Result<OpeningPlan> {
    prepare_opening_with_trace(input, stopped, None)
}

pub(crate) fn prepare_opening_save_until(
    input: &OpeningInput,
    stopped: &dyn Fn() -> bool,
) -> Result<(OpeningPlan, Vec<String>)> {
    let mut positions = Vec::new();
    let plan = prepare_opening_with_trace(input, stopped, Some(&mut positions))?;
    Ok((plan, positions))
}

fn prepare_opening_with_trace(
    input: &OpeningInput,
    stopped: &dyn Fn() -> bool,
    trace: Option<&mut Vec<String>>,
) -> Result<OpeningPlan> {
    let name = name(&input.name)?.to_owned();
    ensure!(
        matches!(input.color.as_str(), "white" | "black"),
        "select a practice color"
    );
    let mut cards = Vec::new();
    let route = visit_opening_replies(
        &input.route,
        input.start_at,
        &input.color,
        trace,
        |board, prefix, movement, position, version| {
            ensure!(!stopped(), "Opening preparation expired");
            cards.push((board.fullmoves(), position, version, chess::fen(board),
                serde_json::to_string(&[movement])?, prefix.moves.len()));
            Ok(())
        },
    )?;
    ensure!(
        !cards.is_empty(),
        "the continuation needs a move for the selected color"
    );
    let edges = crate::opening_edges::prepare(&route, stopped)?;
    let moves = serde_json::to_string(&route.moves)?;
    let fen = route.fen.clone();
    let encoded = serde_json::to_string(&route)?;
    let shared = std::sync::Arc::new(route);
    let cards = cards.into_iter().map(|(ply, position, version, fen, answers, prefix_len)| OpeningCard {
        ply, position, version, fen, answers, prefix_len, context: shared.clone(),
    }).collect();
    let route = encoded;
    Ok(OpeningPlan {
        edges,
        name,
        color: input.color.clone(),
        fen,
        moves,
        line_key: opening_line_key(&input.color, &route, input.start_at),
        route,
        start_at: input.start_at,
        cards,
    })
}

/// Populate derived identity and an alias for each non-authoritative retained row.
/// The caller holds the stopped database's exclusive lock and a migration transaction.
pub fn migrate_opening_identities(db: &Connection) -> Result<()> {
    db.execute_batch(include_str!("opening_identity_columns.sql"))?;
    let mut scan = db.prepare("SELECT id,color,route,start_at FROM openings ORDER BY rowid")?;
    let mut rows = scan.query([])?;
    let mut update =
        db.prepare("UPDATE openings SET line_key=?1,canonical_route=?2 WHERE id=?3")?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let color: String = row.get(1)?;
        let start_at: usize = row.get(3)?;
        let input: Route = serde_json::from_str(row.get_ref(2)?.as_str()?)
            .with_context(|| format!("Read retained opening {id}"))?;
        let canonical = canonical_opening_route(&input, start_at, |_, _, _, _| Ok(()))
            .with_context(|| format!("Canonicalize retained opening {id}"))?;
        let route = serde_json::to_string(&canonical)?;
        update.execute((opening_line_key(&color, &route, start_at), route, id))?;
    }
    let duplicate_roots: i64 = db.query_row(
        "SELECT count(*) FROM (SELECT 1 FROM openings WHERE id=repertoire_id
          GROUP BY name,color,line_key HAVING count(*)>1)",
        [],
        |row| row.get(0),
    )?;
    ensure!(
        duplicate_roots == 0,
        "Opening migration found {duplicate_roots} equivalent root groups across separate repertoires"
    );
    db.execute_batch(include_str!("opening_identity.sql"))?;
    Ok(())
}

pub const GAP_MEMBERSHIP_CURSOR: &str = "ALTER TABLE gap_batch ADD COLUMN indexed INTEGER NOT NULL DEFAULT 0 CHECK(indexed BETWEEN 0 AND card)";

/// Only an unfinished predecessor line can have an accepted prefix without
/// its schema-44 membership. Backfill that prefix in bounded writer turns.
pub(super) fn index_predecessor_prefix(
    db: &Connection,
    plan: &OpeningPlan,
    repertoire: &str,
    indexed: usize,
    card: usize,
) -> Result<usize> {
    ensure!(
        indexed < card && card <= plan.cards.len(),
        "Invalid saved opening checkpoint"
    );
    let end = card.min(indexed + ONLINE_WRITE_LIMIT - 1);
    let (line, _) = opening_destination(db, plan, Some(repertoire))?;
    membership(db, &line, repertoire, &plan.cards[indexed..end], true)?;
    Ok(end)
}

fn membership(db: &Connection, line: &str, repertoire: &str, cards: &[OpeningCard], checkpoint: bool) -> Result<()> {
    // A durable partial line owns each reference, even when another
    // unpublished generation inserted the same immutable pair first.
    let mut insert = db.prepare_cached(if checkpoint {
        "INSERT INTO opening_reply_line(card,line) VALUES(?1,?2)
         ON CONFLICT(card,line) DO UPDATE SET provisional=0 WHERE provisional=1"
    } else {
        "INSERT OR IGNORE INTO opening_reply_line(card,line) VALUES(?1,?2)"
    })?;
    for card in cards {
        insert.execute((card.id(repertoire), line))?;
    }
    Ok(())
}

/// Stopped migration. Stream published lines and index exactly the replies
/// they own. Archived lines acquire their references on reactivation.
pub fn migrate_opening_membership(db: &Connection) -> Result<()> {
    db.execute_batch(include_str!("opening_membership.sql"))?;
    db.execute_batch(include_str!("opening_line_label.sql"))?;
    db.execute_batch(GAP_MEMBERSHIP_CURSOR)?;
    let mut scan =
        db.prepare("SELECT id,repertoire_id,color,route,start_at FROM authored_openings")?;
    let mut rows = scan.query([])?;
    let mut insert =
        db.prepare("INSERT OR IGNORE INTO opening_reply_line(card,line) VALUES(?1,?2)")?;
    while let Some(row) = rows.next()? {
        let line = row.get_ref(0)?.as_str()?;
        let repertoire = row.get_ref(1)?.as_str()?;
        let color = row.get_ref(2)?.as_str()?;
        let route = serde_json::from_str(row.get_ref(3)?.as_str()?)?;
        visit_opening_replies(&route, row.get(4)?, color, None, |_, _, _, position, version| {
            insert.execute((opening_card_id(repertoire, &position, &version), line))?;
            Ok(())
        })
        .with_context(|| format!("Index saved opening {line}"))?;
    }
    Ok(())
}

pub(super) fn opening_card_id(repertoire: &str, position: &str, version: &str) -> String {
    chess::id(&["opening-card-v1", repertoire, position, version])
}

impl OpeningCard {
    pub(super) fn id(&self, repertoire: &str) -> String {
        opening_card_id(repertoire, &self.position, &self.version)
    }
}

/// Eligibility belongs to the exact saved reply version. Removing its last
/// owner retires it for authoring without releasing a pre-existing hold.
fn publishable_retirement(db: &Connection, card: &str) -> Result<Option<bool>> {
    let state = db
        .query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM current_opening_cards WHERE id=?1),
             coalesce((SELECT quarantined FROM current_opening_cards WHERE id=?1),quarantined)
             FROM cards WHERE id=?1",
            [card],
            |row| Ok((row.get::<_, bool>(0)?, row.get::<_, bool>(1)?)),
        )
        .optional()?;
    match state {
        Some((_, true)) => Err(OpeningConflict {
            message: "This reply version is quarantined after a saved repertoire conflict.".into(),
            replies: None,
        }
        .into()),
        other => Ok(other.map(|(retired, _)| retired)),
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ReplyPublication {
    New,
    Current,
    Restored,
}

pub(crate) fn reply_publication(db: &Connection, card: &str) -> Result<ReplyPublication> {
    Ok(match publishable_retirement(db, card)? {
        None => ReplyPublication::New,
        Some(false) => ReplyPublication::Current,
        Some(true) => ReplyPublication::Restored,
    })
}

#[cfg(test)]
pub(crate) use crate::db::interactive::opening_authoring::{apply_opening, save_opening};

/// Schema 17's hash is retained for completed Gaps batch prefixes. PGN
/// parsing already emitted canonical UCI for every one of those input routes.
pub fn legacy_opening_id(plan: &OpeningPlan, inherited_book: Option<&str>) -> String {
    chess::id(&[
        "opening-v1",
        inherited_book.unwrap_or(""),
        &plan.name,
        &plan.color,
        &plan.fen,
        &plan.moves,
        &plan.start_at.to_string(),
    ])
}

/// Resolve a completed predecessor batch line, including a retained
/// archived or aliased row, by its original exact Catalog identity.
pub(crate) fn retained_gap_line_id(
    db: &Connection,
    plan: &OpeningPlan,
    repertoire: &str,
) -> Result<String> {
    let id = legacy_opening_id(plan, Some(repertoire));
    let mut present = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM openings WHERE id=?1 AND repertoire_id=?2 AND color=?3)",
    )?;
    ensure!(
        present.query_row((&id, repertoire, &plan.color), |row| row.get::<_, bool>(0))?,
        "A completed Gaps line is missing from the predecessor checkpoint"
    );
    Ok(id)
}

pub(super) fn opening_destination(
    db: &Connection,
    plan: &OpeningPlan,
    inherited_book: Option<&str>,
) -> Result<(String, String)> {
    let repertoire = if let Some(repertoire) = inherited_book {
        repertoire.to_owned()
    } else {
        // Explicit New accepts the proposed repertoire label. Equivalent
        // delivery reuses the same root across move spellings.
        let root: Option<String> = db
            .query_row(
                "SELECT id FROM openings
             WHERE id=repertoire_id AND name=?1 AND color=?2 AND line_key=?3",
                (&plan.name, &plan.color, &plan.line_key),
                |row| row.get(0),
            )
            .optional()?;
        let Some(root) = root else {
            let id = legacy_opening_id(plan, None);
            return Ok((id.clone(), id));
        };
        root
    };
    let existing = db
        .query_row(
            "SELECT o.id,p.available FROM openings o
             CROSS JOIN opening_drill_path_input p ON p.id=o.id
             WHERE (o.repertoire_id,o.color,o.line_key)=(?1,?2,?3) AND o.alias_of IS NULL",
            (&repertoire, &plan.color, &plan.line_key),
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
        )
        .optional()?;
    let id = match existing {
        Some((id, true)) => id,
        Some((_, false)) => return Err(RouteUnavailable.into()),
        None => chess::id(&["opening-in-repertoire-v2", &repertoire, &plan.line_key]),
    };
    Ok((id, repertoire))
}

pub(crate) struct OpeningWrite<'a> {
    plan: &'a OpeningPlan,
    cards: &'a [OpeningCard],
    finish_line: bool,
    id: String,
    repertoire: String,
    pub(crate) base_writes: usize,
    pub(crate) replies: Vec<ReplyWrite<'a>>,
}

pub(crate) struct ReplyWrite<'a> {
    pub(crate) id: String,
    pub(crate) publication: ReplyPublication,
    payload: &'a OpeningCard,
}

impl OpeningWrite<'_> {
    pub(crate) fn publish_reply(&self, db: &Connection, reply: &ReplyWrite<'_>) -> Result<()> {
        insert_reply_payload(
            db,
            &self.plan.name,
            &self.plan.color,
            &self.repertoire,
            &reply.id,
            reply.payload,
            false,
        )?;
        if matches!(reply.publication, ReplyPublication::Restored) {
            restore_reply_metadata(db, &reply.id, &self.plan.name, &reply.payload.context_json()?)?;
        }
        Ok(())
    }

    pub(crate) fn finish(self, db: &Connection) -> Result<SavedOpening> {
        membership(db, &self.id, &self.repertoire, self.cards, !self.finish_line)?;
        if self.finish_line {
            insert_line_payload(db, self.plan, &self.repertoire, &self.id, false)?;
        }
        Ok(SavedOpening {
            id: self.id,
            repertoire: RepertoireScope {
                id: self.repertoire,
                color: self.plan.color.clone(),
            },
        })
    }
}

pub(crate) fn prepare_opening_write<'a>(
    db: &Connection,
    plan: &'a OpeningPlan,
    inherited_book: Option<&str>,
    budget: Option<usize>,
    cards: &'a [OpeningCard],
    finish_line: bool,
) -> Result<OpeningWrite<'a>> {
    prepare_replacing_write(db,plan,inherited_book,budget,cards,finish_line,&[])
}

pub(crate) fn prepare_replacing_write<'a>(
    db: &Connection,
    plan: &'a OpeningPlan,
    inherited_book: Option<&str>,
    budget: Option<usize>,
    cards: &'a [OpeningCard],
    finish_line: bool,
    retired: &[String],
) -> Result<OpeningWrite<'a>> {
    let (id, repertoire) = opening_destination(db, plan, inherited_book)?;
    let new_choice = inherited_book.is_none()
        && !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM repertoire_choices WHERE repertoire_id=?1 AND color=?2)",
            (&repertoire, &plan.color),
            |row| row.get::<_, bool>(0),
        )?;
    let mut pending: std::collections::HashMap<String, (String, &OpeningCard)> =
        std::collections::HashMap::new();
    for card in cards {
        let card_id = card.id(&repertoire);
        let prior = db.query_row(
            "SELECT id,quarantined,answers FROM current_opening_cards WHERE repertoire_id=?1 AND position_id=?2
             ORDER BY quarantined LIMIT 1",
            params![repertoire,card.position],
            |row| Ok((row.get::<_,String>(0)?,row.get::<_,bool>(1)?,row.get::<_,String>(2)?)),
        ).optional()?;
        if prior
            .as_ref()
            .is_some_and(|(_, quarantined, _)| *quarantined)
        {
            return Err(OpeningConflict {
                message: format!("Move {}: this repertoire has conflicting replies at this position awaiting resolution.", card.ply),
                replies: None,
            }.into());
        }
        // Ignore only an explicitly confirmed retirement in this publication.
        let prior = prior.filter(|(id,_,_)|retired.binary_search(id).is_err());
        if let Some((saved_id, _, answers)) = prior {
            if saved_id != card_id {
                return Err(OpeningConflict {
                    message: format!(
                        "Move {}: this repertoire already has a different reply at this position.",
                        card.ply
                    ),
                    replies: conflicting_replies(card, &answers),
                }
                .into());
            }
        } else if let Some((earlier_id, earlier)) = pending.get(&card.position) {
            if *earlier_id != card_id {
                let message = match (
                    reply_san(&card.fen, &earlier.answers),
                    reply_san(&card.fen, &card.answers),
                ) {
                    (Some(earlier), Some(proposed)) => format!(
                        "Move {} returns to a position where this line played {earlier}. This move proposes {proposed}.",
                        card.ply
                    ),
                    _ => format!(
                        "Move {}: the submitted line has two different replies at this position.",
                        card.ply
                    ),
                };
                return Err(OpeningConflict {
                    message,
                    replies: None,
                }
                .into());
            }
        } else {
            pending.insert(card.position.clone(), (card_id, card));
        }
    }
    let mut base_writes =
        usize::from(finish_line) * OPENING_LINE_WRITES + 3 * usize::from(new_choice);
    if let Some(limit) = budget {
        if finish_line {
            base_writes += plan.edges.len().saturating_sub(crate::opening_edges::count(db, &repertoire, &plan.color, &id)?);
        }
        ensure!(base_writes <= limit, OverBudget);
        let mut probe = db.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM opening_reply_line WHERE card=?1 AND line=?2)",
        )?;
        for card in cards
            .iter()
            .map(|card| card.id(&repertoire))
            .collect::<std::collections::BTreeSet<_>>()
        {
            if !probe.query_row((&card, &id), |row| row.get::<_, bool>(0))? {
                base_writes += 1;
                ensure!(base_writes <= limit, OverBudget);
            }
        }
    }
    let replies = pending
        .into_values()
        .map(|(id, payload)| {
            let publication = reply_publication(db, &id)?;
            Ok(ReplyWrite {
                id,
                publication,
                payload,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(OpeningWrite {
        plan,
        cards,
        finish_line,
        id,
        repertoire,
        base_writes,
        replies,
    })
}

#[derive(Deserialize, Serialize)]
pub(crate) struct RepertoireScope {
    pub(crate) id: String,
    pub(crate) color: String,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct SavedOpening {
    pub(crate) id: String,
    pub(crate) repertoire: RepertoireScope,
}

pub(super) fn insert_reply_payload(
    db: &Connection,
    name: &str,
    color: &str,
    repertoire: &str,
    id: &str,
    card: &OpeningCard,
    staging: bool,
) -> Result<()> {
    db.execute(
        "INSERT INTO cards(id,kind,title,color,fen,position_id,answers,repertoire_id,answer_version,context,opening_retired)
         VALUES (?1,'opening',?2,?3,?4,?5,?6,?7,?8,?9,?10)
         ON CONFLICT(id) DO UPDATE SET opening_retired=0
         WHERE NOT excluded.opening_retired AND NOT EXISTS(SELECT 1 FROM current_opening_cards WHERE id=?1)",
        params![id,name,color,card.fen,card.position,card.answers,repertoire,card.version,card.context_json()?,staging],
    )?;
    Ok(())
}

pub(super) fn insert_line_payload(
    db: &Connection,
    plan: &OpeningPlan,
    repertoire: &str,
    id: &str,
    staging: bool,
) -> Result<()> {
    if staging {
        db.execute(
            "INSERT INTO openings(id,repertoire_id,name,color,route,start_at,line_key,canonical_route,archived,draft_payload)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?5,1,1) ON CONFLICT(id) DO NOTHING",
            params![id,repertoire,plan.name,plan.color,plan.route,plan.start_at,plan.line_key],
        )?;
        return Ok(());
    }
    // The writer serializes this generation's contiguous prefix with
    // publication. Replacement already checked its edges and cleared the plan.
    if !plan.edges.is_empty() {
        let indexed = crate::opening_edges::count(db, repertoire, &plan.color, id)?;
        let suffix = plan.edges.get(indexed..).ok_or(RouteUnavailable)?;
        if !suffix.is_empty() {
            crate::opening_edges::write(db, repertoire, &plan.color, id, suffix, indexed)?;
        }
    }
    let restoring = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM openings WHERE id=?1)
           AND NOT EXISTS(SELECT 1 FROM authored_openings WHERE id=?1)",
        [id],
        |row| row.get::<_, bool>(0),
    )?;
    db.execute(
        "INSERT INTO openings(id,repertoire_id,name,color,route,start_at,line_key,canonical_route,archived)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?5,0)
         ON CONFLICT(id) DO UPDATE SET archived=0
         WHERE NOT EXISTS(SELECT 1 FROM authored_openings WHERE id=?1)",
        params![id,repertoire,plan.name,plan.color,plan.route,plan.start_at,plan.line_key],
    )?;
    if restoring {
        record_line_label(db, repertoire, id, &plan.name)?;
    }
    Ok(())
}

/// A fresh authoring intent gives a reactivated route its label. The archived
/// payload's creation label and the previously authorized labels remain intact.
fn record_line_label(db: &Connection, repertoire: &str, line: &str, name: &str) -> Result<()> {
    db.execute(
        "INSERT INTO opening_line_label(line,revision,name)
         SELECT ?2,revision,?3 FROM opening_line_revision WHERE repertoire=?1",
        (repertoire, line, name),
    )?;
    Ok(())
}

/// A reactivated version takes current display and context from its authoring
/// intent. The original payload remains available for accepted attempts.
fn restore_reply_metadata(db: &Connection, card: &str, title: &str, context: &str) -> Result<()> {
    db.execute(
        "UPDATE opening_catalog_reply AS m SET title=?2,context=?3
         WHERE (m.repertoire,m.color,m.generation,m.card)=(
             SELECT h.repertoire,h.color,h.generation,c.id
             FROM cards c CROSS JOIN opening_catalog_head h
               ON (h.repertoire,h.color)=(coalesce(c.repertoire_id,''),c.color)
             WHERE c.id=?1 AND c.kind='opening'
         ) AND (coalesce(m.title,(SELECT title FROM cards WHERE id=?1)),
                coalesce(m.context,(SELECT context FROM cards WHERE id=?1))) IS NOT (?2,?3)",
        (card, title, context),
    )?;
    Ok(())
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum OpeningDestination {
    New,
    Existing { repertoire_id: String },
}

const TACTIC_FIELDS: &str = "id,name,route,game_id,game_ply,source_url";

/// One normalized Catalog answer for optional position analysis. Catalog alone
/// classifies source groups and decides which publications the feeder visits.
pub(crate) fn published_analysis_move(
    db: &Connection,
    source: u8,
    row: i64,
    index: usize,
) -> Result<Option<chess::PublishedMove>> {
    let record = db
        .query_row(
            "SELECT c.rowid,CASE WHEN octet_length(c.fen)<=256 THEN c.fen END,
         CASE WHEN octet_length(c.answers)<=16384 THEN c.answers END,
         CASE WHEN c.kind='opening' THEN CASE WHEN EXISTS(SELECT 1
              FROM current_opening_catalog_reply m WHERE m.card=c.id) THEN 2 ELSE -1 END
              WHEN c.retired OR c.quarantined THEN -1
              WHEN c.tactic_captured THEN 0
              WHEN c.source_game_id IS NOT NULL AND c.source_ply IS NOT NULL THEN 1 ELSE 0 END
         FROM cards c WHERE c.rowid>=?1 AND c.rowid>0 ORDER BY c.rowid LIMIT 1",
            [row],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, i32>(3)?,
                ))
            },
        )
        .optional()?;
    Ok(record.map(|(key, fen, answers, group)| {
        let index = if key == row { index } else { 0 };
        let position = fen
            .zip(answers)
            .filter(|_| group == i32::from(source))
            .and_then(|(fen, answers)| {
                let movement = serde_json::from_str::<Vec<String>>(&answers)
                    .ok()?
                    .into_iter()
                    .nth(index)?;
                Some((fen, movement))
            });
        chess::PublishedMove {
            row: key,
            index,
            position,
        }
    }))
}

fn tactic_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Tactic> {
    let route: String = row.get(2)?;
    Ok(Tactic {
        id: row.get(0)?,
        name: row.get(1)?,
        route: serde_json::from_str(&route).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, error.into())
        })?,
        source_game: row.get(3)?,
        source_ply: row.get(4)?,
        source_url: row.get(5)?,
    })
}

/// The publisher's recorded occurrence and the decision it addresses.
pub(crate) struct TacticOrigin {
    pub game: String,
    pub ply: usize,
    pub position: String,
}

pub(crate) fn tactic_origin(db: &Connection, card: &str) -> Result<Option<TacticOrigin>> {
    let row = db.query_row(
        "SELECT t.game_id,t.game_ply,CASE WHEN octet_length(c.fen)<=512 THEN c.fen END
         FROM tactics t JOIN cards c ON c.id=t.id
         WHERE t.id=?1 AND t.game_id IS NOT NULL AND t.game_ply IS NOT NULL",
        [card],
        |row| Ok((row.get(0)?, row.get(1)?, row.get::<_, String>(2)?)),
    ).optional()?;
    row.map(|(game, ply, fen)| Ok(TacticOrigin {
        game, ply, position: chess::position_id(&chess::position(&fen)?),
    })).transpose()
}

pub(crate) struct GameMaterialRecipe {
    pub label: String,
    pub theme: chess::PuzzleTheme,
    pub branches: Vec<crate::full_line::Branch>,
}

/// Address the active, already-qualified material recipe owned by this occurrence.
/// A predecessor capture retains its typed theme when bound to published branches.
pub(crate) fn game_material_recipe(
    db: &Connection, game: &str, ply: usize, fen: &str, played: &str,
) -> Result<Option<GameMaterialRecipe>> {
    let saved: Option<(String, Option<String>, Option<String>, bool, bool)> = db.query_row(
        "SELECT t.name,CASE WHEN octet_length(c.answers)<=4096 THEN c.answers END,
                CASE WHEN octet_length(v.branches)<=65536 THEN v.branches END,l.card IS NOT NULL,t.game_discovery
         FROM tactics t JOIN cards c ON c.id=t.id
         LEFT JOIN lichess_cards l ON l.card=t.id
         LEFT JOIN lichess_versions v ON v.puzzle=l.puzzle AND v.version=l.version AND v.fen=c.fen
         WHERE t.game_id=?1 AND t.game_ply=?2 AND c.fen=?3 AND c.played_move=?4
           AND t.retired=0 AND c.quarantined=0 AND c.kind='tactic'
           AND ((l.card IS NULL AND t.game_discovery=0) OR v.branches IS NOT NULL)",
        params![game, ply, fen, played], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
    ).optional()?;
    let Some((label, Some(answers), branches, full_line, discovery)) = saved else { return Ok(None) };
    let Ok(answers) = serde_json::from_str::<Vec<String>>(&answers) else { return Ok(None) };
    if answers.iter().any(|root| root == played) {
        return Ok(None);
    }
    let (theme, branches) = if let Some(branches) = branches {
        let Ok(branches) = serde_json::from_str::<Vec<crate::full_line::Branch>>(&branches) else { return Ok(None) };
        let roots = branches.iter().filter_map(|branch| branch.moves.first()).collect::<std::collections::BTreeSet<_>>();
        if roots != answers.iter().collect() {
            return Ok(None);
        }
        let theme = if discovery { chess::PuzzleTheme::Unclassified } else { chess::PuzzleTheme::HangingPiece };
        (theme, branches)
    } else if full_line {
        return Ok(None);
    } else {
        let branches = answers.into_iter().map(|movement| crate::full_line::Branch {
            moves: vec![movement], endings: Vec::new(), checkmate_finish: false,
        }).collect();
        (chess::PuzzleTheme::HangingPiece, branches)
    };
    Ok(Some(GameMaterialRecipe { label, theme, branches }))
}

#[cfg(test)]
pub fn tactics(db: &Connection, after: &str) -> Result<Vec<Tactic>> {
    tactics_page(db, after, "tactic_listed", ">", "")
}

pub(crate) fn personal_tactics(db: &Connection, after: &str) -> Result<Vec<Tactic>> {
    tactics_page(db, after, "tactic_personal_listed", ">", "AND game_id IS NULL")
}

pub(crate) fn personal_preview(db: &Connection, id: &str) -> Result<Vec<Tactic>> {
    tactics_page(db, id, "tactic_personal_listed", "=", "AND game_id IS NULL")
}

/// Keyset page for optional background lesson analysis, never a Study read.
pub(crate) fn lesson_routes(db: &Connection, after: &str, full_line: bool) -> Result<Vec<(String, Option<Route>)>> {
    let mut query = db.prepare(if full_line {
        "SELECT CAST(v.rowid AS TEXT), CASE WHEN octet_length(v.fen)<=128 AND octet_length(v.moves)<=16384
         AND ((b.version=v.version AND COALESCE(t.retired,0)=0)
              OR EXISTS(SELECT 1 FROM lichess_members m WHERE m.puzzle=v.puzzle AND m.version=v.version))
         THEN json_object('fen',v.fen,'moves',json(CASE WHEN json_valid(v.moves) THEN v.moves END)) END
         FROM lichess_versions v LEFT JOIN lichess_cards b ON b.puzzle=v.puzzle
         LEFT JOIN tactics t ON t.id=b.card
         WHERE v.rowid>CAST(? AS INTEGER) ORDER BY v.rowid LIMIT 8"
    } else {
        "SELECT t.id, CASE WHEN t.retired=0 AND octet_length(t.route)<=16384 AND b.card IS NULL
         THEN t.route END FROM tactics t LEFT JOIN lichess_cards b ON b.card=t.id
         WHERE t.id>? ORDER BY t.id LIMIT 8"
    })?;
    let rows = query.query_map([after], |row| Ok((row.get::<_,String>(0)?, row.get::<_,Option<String>>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows.into_iter().map(|(id, route)| (id, route.and_then(|s| serde_json::from_str(&s).ok()))).collect())
}

fn tactics_page(db: &Connection, after: &str, index: &str, comparison: &str, predicate: &str) -> Result<Vec<Tactic>> {
    let mut q = db.prepare(&format!(
        "WITH page AS MATERIALIZED (
             SELECT id,name,route,game_id,game_ply,source_url
             FROM tactics INDEXED BY {index} WHERE id{comparison}?1 AND retired=0 {predicate} ORDER BY id LIMIT 100
         )
         SELECT page.id,page.name,
                CASE WHEN v.fen IS NULL THEN page.route
                     ELSE json_object('fen',v.fen,'moves',json(v.moves)) END,
                page.game_id,page.game_ply,page.source_url
         FROM page
         LEFT JOIN lichess_cards b ON b.card=page.id
         LEFT JOIN lichess_versions v ON v.puzzle=b.puzzle AND v.version=b.version
         ORDER BY page.id",
    ))?;
    Ok(q.query_map([after], tactic_row)?
        .collect::<rusqlite::Result<_>>()?)
}

/// Save a validated authored import and return the catalog row in the same transaction.
#[cfg(test)]
pub fn apply_authored_tactic(
    db: &rusqlite::Transaction<'_>,
    plan: &TacticPlan,
    source_url: Option<&str>,
) -> Result<Tactic> {
    apply_authored_tactic_intake(db, plan, source_url, AuthoredTacticIntake::Import)
}

#[derive(Clone, Copy)]
pub(crate) enum AuthoredTacticIntake {
    Import,
    Capture,
}

pub(crate) fn apply_authored_tactic_intake(
    db: &rusqlite::Transaction<'_>,
    plan: &TacticPlan,
    source_url: Option<&str>,
    intake: AuthoredTacticIntake,
) -> Result<Tactic> {
    // Existing personal content needs validation, not another parent
    // INSERT. With triggers, SQLite also prepares dependent attempt FK
    // checks on an INSERT that would ultimately hit DO NOTHING.
    let id = plan.id().to_owned();
    let saved = match authored_tactic_revision(db, &id)? {
        Some(saved) => saved,
        None => {
            apply_tactic_intake(db, plan, intake)?;
            authored_tactic_revision(db, &id)?.ok_or(AuthoredTacticConflict)?
        }
    };
    ensure!(!saved.retired, RetiredTactic);
    ensure!(plan.matches_authored(&saved)?, AuthoredTacticConflict);
    db.execute(
        "UPDATE cards SET personal_editable=1 WHERE id=?1 AND personal_editable=0",
        [&id],
    )?;
    if let Some(source_url) = source_url {
        db.execute(
            "UPDATE tactics SET source_url=?2 WHERE id=?1 AND source_url IS NULL",
            params![id, source_url],
        )?;
    }
    authored_tactic(db, &id)
}

#[derive(Debug)]
pub struct RetiredTactic;

impl std::fmt::Display for RetiredTactic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This puzzle was retired after its starting position was corrected.")
    }
}

impl std::error::Error for RetiredTactic {}

#[derive(Debug)]
pub struct AuthoredTacticConflict;

impl std::fmt::Display for AuthoredTacticConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This puzzle identity already has a different stored start or solution.")
    }
}

impl std::error::Error for AuthoredTacticConflict {}

/// Immutable authored content and its catalog-owned availability, by exact ID.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct AuthoredTacticRevision {
    pub route: Route,
    pub fen: String,
    pub color: String,
    pub position: String,
    pub answers: Vec<String>,
    pub retired: bool,
    pub capture_order: Option<i64>,
}

pub(crate) struct AuthoredTacticAuditContent {
    pub color: Option<String>,
    pub fen: Option<String>,
    pub route: Option<String>,
    pub answers: Option<String>,
    pub position: Option<String>,
    pub catalog_binding: bool,
    pub retired: bool,
}

pub(crate) struct AuthoredTacticAuditRow {
    pub id: String,
    pub content: AuthoredTacticAuditContent,
    pub source: Option<String>,
    pub active: bool,
}

// Use the same bounded content and binding for the page and for each side of
// a repair, even when the matching side lives on a different page.
const AUTHORED_TACTIC_AUDIT_CONTENT: &str = "CASE WHEN octet_length(c.color)<=8 THEN c.color END,
     CASE WHEN octet_length(c.fen)<=256 THEN c.fen END,
     CASE WHEN octet_length(t.route)<=16384 THEN t.route END,
     CASE WHEN octet_length(c.answers)<=16384 THEN c.answers END,
     CASE WHEN octet_length(c.position_id)<=64 THEN c.position_id END,
     COALESCE(c.kind='tactic' AND c.retired=t.retired AND t.game_ply IS NULL
              AND c.source_game_id IS NULL AND c.source_ply IS NULL,0),
     t.retired";

fn authored_tactic_audit_content(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<AuthoredTacticAuditContent> {
    let text = |column: usize| -> rusqlite::Result<Option<String>> {
        Ok(row.get_ref(column)?.as_str().ok().map(str::to_owned))
    };
    Ok(AuthoredTacticAuditContent {
        color: text(0)?,
        fen: text(1)?,
        route: text(2)?,
        answers: text(3)?,
        position: text(4)?,
        catalog_binding: row.get(5)?,
        retired: row.get(6)?,
    })
}

pub(crate) fn authored_tactic_audit_page(
    db: &Connection,
    after: &str,
    limit: usize,
) -> Result<Vec<AuthoredTacticAuditRow>> {
    let mut query = db.prepare(&format!(
        "SELECT {AUTHORED_TACTIC_AUDIT_CONTENT},t.id,
                CASE WHEN octet_length(t.source_url)<=4096 THEN t.source_url END,
                COALESCE(c.quarantined=0 AND c.retired=0 AND c.opening_retired=0,0)
         FROM tactics t LEFT JOIN cards c ON c.id=t.id
         WHERE t.game_id IS NULL AND t.id>?1 ORDER BY t.id LIMIT ?2",
    ))?;
    Ok(query
        .query_map((after, limit), |row| {
            Ok(AuthoredTacticAuditRow {
                content: authored_tactic_audit_content(row)?,
                id: row.get(7)?,
                source: row.get_ref(8)?.as_str().ok().map(str::to_owned),
                active: row.get(9)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// Read one authored revision within the audit page's field budget. Missing,
/// incomplete or over-limit evidence cannot establish the retained revision.
pub(crate) fn authored_tactic_audit_revision(
    db: &Connection,
    id: &str,
) -> Result<Option<AuthoredTacticRevision>> {
    let row = db
        .query_row(
            &format!(
                "SELECT {AUTHORED_TACTIC_AUDIT_CONTENT},c.capture_order
                 FROM tactics t JOIN cards c ON c.id=t.id
                 WHERE t.id=?1 AND t.game_id IS NULL",
            ),
            [id],
            |row| Ok((authored_tactic_audit_content(row)?, row.get(7)?)),
        )
        .optional()?;
    let Some((
        AuthoredTacticAuditContent {
            color: Some(color),
            fen: Some(fen),
            route: Some(route),
            answers: Some(answers),
            position: Some(position),
            catalog_binding: true,
            retired,
        },
        capture_order,
    )) = row
    else {
        return Ok(None);
    };
    Ok(Some(AuthoredTacticRevision {
        route: serde_json::from_str(&route)?,
        fen,
        color,
        position,
        answers: serde_json::from_str(&answers)?,
        retired,
        capture_order,
    }))
}

pub(crate) fn authored_tactic_revision(
    db: &Connection,
    id: &str,
) -> Result<Option<AuthoredTacticRevision>> {
    let row: Option<(String, String, String, String, String, bool, bool, Option<i64>)> = db
        .query_row(
            "SELECT t.route,c.fen,c.color,c.position_id,c.answers,t.retired,c.retired,c.capture_order
             FROM tactics t JOIN cards c ON c.id=t.id WHERE t.id=?1 AND t.game_id IS NULL
             AND t.game_ply IS NULL AND c.kind='tactic' AND c.source_game_id IS NULL AND c.source_ply IS NULL",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)),
        )
        .optional()?;
    row.map(
        |(route, fen, color, position, answers, retired, projected, capture_order)| {
            ensure!(
                retired == projected,
                "Disagreeing tactic retirement for {id}"
            );
            Ok(AuthoredTacticRevision {
                route: serde_json::from_str(&route)?,
                fen,
                color,
                position,
                answers: serde_json::from_str(&answers)?,
                retired,
                capture_order,
            })
        },
    )
    .transpose()
}

pub(crate) fn retire_authored_tactic(db: &Connection, id: &str) -> Result<()> {
    ensure!(
        db.execute(
            "UPDATE tactics SET retired=1 WHERE id=?1 AND game_id IS NULL AND retired=0",
            [id],
        )? == 1,
        "Expected an active authored tactic to retire"
    );
    Ok(())
}

pub(crate) fn rename_authored_tactic(
    db: &rusqlite::Transaction<'_>,
    id: &str,
    title: &str,
) -> Result<()> {
    let title = name(title)?;
    ensure!(
        db.execute(
            "UPDATE tactics SET name=?2 WHERE id=?1 AND retired=0 AND game_id IS NULL AND game_ply IS NULL",
            (id, title),
        )? == 1,
        "Expected an active authored tactic to rename"
    );
    ensure!(
        db.execute(
            "UPDATE cards SET title=?2 WHERE id=?1 AND personal_editable=1",
            (id, title),
        )? == 1,
        "Expected a personal Study card to rename"
    );
    Ok(())
}

pub(crate) struct CardEditorBasis {
    pub kind: String,
    pub title: String,
    pub opening: Option<(i64, String)>,
    pub answers: String,
    pub personal_tactic: bool,
}

pub(crate) fn card_editor_basis(db: &Connection, card: &str) -> Result<Option<CardEditorBasis>> {
    Ok(db
        .query_row(
            "SELECT c.kind,substr(c.title,1,256),c.answer_version,c.answers,
                    CASE WHEN c.kind='opening' THEN (
                        SELECT epoch FROM current_opening_catalog_reply WHERE card=?1
                    ) END, raw.personal_editable
             FROM cards raw JOIN active_cards c ON c.id=raw.id WHERE raw.id=?1",
            [card],
            |row| {
                let epoch: Option<i64> = row.get(4)?;
                let answer: Option<String> = row.get(2)?;
                Ok(CardEditorBasis {
                    kind: row.get(0)?,
                    title: row.get(1)?,
                    opening: epoch.zip(answer),
                    answers: row.get(3)?,
                    personal_tactic: row.get(5)?,
                })
            },
        )
        .optional()?)
}

pub(crate) fn card_answer_route(db: &Connection, card: &str) -> Result<Route> {
    let (fen, answers): (String, String) = db.query_row(
        "SELECT fen,answers FROM active_cards WHERE id=?1",
        [card],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let answers: Vec<String> = serde_json::from_str(&answers)?;
    let movement = answers
        .into_iter()
        .next()
        .context("The card has no saved move")?;
    Ok(Route {
        fen,
        moves: vec![movement],
    })
}

pub fn authored_tactic(db: &Connection, id: &str) -> Result<Tactic> {
    Ok(db.query_row(
        &format!("SELECT {TACTIC_FIELDS} FROM tactics WHERE id=?1 AND game_id IS NULL"),
        [id],
        tactic_row,
    )?)
}

pub struct TacticInput<'a> {
    pub name: &'a str,
    pub route: &'a Route,
    pub answers: &'a [String],
    pub source: Option<(&'a str, usize, &'a str)>,
}

pub struct TacticPlan {
    name: String,
    route: String,
    id: String,
    fen: String,
    color: String,
    position: String,
    answers: String,
    source: Option<(String, usize, String)>,
}

impl TacticPlan {
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn matches_authored(&self, saved: &AuthoredTacticRevision) -> Result<bool> {
        Ok(self.source.is_none()
            && serde_json::from_str::<Route>(&self.route)? == saved.route
            && self.fen == saved.fen
            && self.color == saved.color
            && self.position == saved.position
            && serde_json::from_str::<Vec<String>>(&self.answers)? == saved.answers)
    }
}

pub fn prepare_tactic(input: TacticInput<'_>) -> Result<TacticPlan> {
    let name = name(input.name)?;
    ensure!(
        !input.answers.is_empty() && !input.route.moves.is_empty(),
        "a puzzle needs an accepted move"
    );
    let board = chess::board_at(input.route, 0)?;
    chess::board_at(input.route, input.route.moves.len())?;
    let mut answers = input
        .answers
        .iter()
        .map(|m| Ok(chess::uci(chess::parse_move(&board, m)?)))
        .collect::<Result<Vec<_>>>()?;
    answers.sort();
    answers.dedup();
    ensure!(
        answers.contains(&chess::uci(chess::parse_move(
            &board,
            &input.route.moves[0]
        )?)),
        "the solution must begin with an accepted move"
    );
    let answers = serde_json::to_string(&answers)?;
    let position_id = chess::position_id(&board);
    let encoded = serde_json::to_string(input.route)?;
    let id = match input.source {
        Some((game, ply, _)) => chess::id(&["game-puzzle-v1", game, &ply.to_string()]),
        None => chess::id(&[
            "pgn-puzzle-v1",
            &position_id,
            &answers,
            &serde_json::to_string(&input.route.moves)?,
        ]),
    };
    let (game, ply, played) = match input.source {
        Some((game, ply, played)) => (Some(game), Some(ply), Some(played)),
        None => (None, None, None),
    };
    Ok(TacticPlan {
        name: name.to_owned(),
        route: encoded,
        id,
        fen: chess::fen(&board),
        color: chess::color_name(board.turn()).to_owned(),
        position: position_id,
        answers,
        source: game
            .zip(ply)
            .zip(played)
            .map(|((game, ply), played)| (game.to_owned(), ply, played.to_owned())),
    })
}

pub fn apply_tactic(db: &Connection, plan: &TacticPlan) -> Result<String> {
    apply_tactic_intake(db, plan, AuthoredTacticIntake::Import)
}

fn apply_tactic_intake(
    db: &Connection,
    plan: &TacticPlan,
    intake: AuthoredTacticIntake,
) -> Result<String> {
    let (game, ply, played) = plan
        .source
        .as_ref()
        .map_or((None, None, None), |(game, ply, played)| {
            (Some(game), Some(ply), Some(played))
        });
    db.execute(
        "INSERT OR IGNORE INTO tactics(id,name,route,game_id,game_ply) VALUES (?1,?2,?3,?4,?5)",
        params![plan.id, plan.name, plan.route, game, ply],
    )?;
    let (capture_column, capture_value) = match intake {
        AuthoredTacticIntake::Import => ("", ""),
        AuthoredTacticIntake::Capture => (",tactic_captured", ",1"),
    };
    db.execute(
        &format!("INSERT INTO cards(id,kind,title,color,fen,position_id,answers,played_move,source_game_id,source_ply{capture_column})
         VALUES (?1,'tactic',?2,?3,?4,?5,?6,?7,?8,?9{capture_value}) ON CONFLICT(id) DO NOTHING"),
        params![
            plan.id,
            plan.name,
            plan.color,
            plan.fen,
            plan.position,
            plan.answers,
            played,
            game,
            ply
        ],
    )?;
    Ok(plan.id.clone())
}

/// The existing verified tactic identity for one game decision.
pub(crate) fn game_study_candidate(db: &Connection, game: &str, ply: i64) -> Result<Option<String>> {
    Ok(db.query_row(
        "SELECT id FROM tactics WHERE game_id=?1 AND game_ply=?2",
        (game, ply), |row| row.get(0),
    ).optional()?)
}

/// Current collection authority for one tactic's rebuildable Queue projection.
pub(crate) fn game_study_due_exempt(db: &Connection, card: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM game_puzzle_study s JOIN lichess_cards b ON b.card=s.card
             WHERE s.card=?1 AND s.publication_current=1 AND (s.bound_puzzle,s.bound_version)=(b.puzzle,b.version)
         )",
        [card], |row| row.get(0),
    )?)
}

pub(crate) fn publish_game_puzzle_day(
    db: &Connection,
    card: &str,
    played_day: Option<chrono::NaiveDate>,
) -> Result<()> {
    db.execute(
        "INSERT INTO game_puzzle_day VALUES(?1,?2)
         ON CONFLICT(card) DO UPDATE SET played_day=excluded.played_day
         WHERE played_day IS NOT excluded.played_day",
        (card, played_day.map(|day| day.to_string())),
    )?;
    Ok(())
}

pub enum GameTacticQualification {
    Absent,
    Published,
    Kept,
    Narrowed,
    Revised,
    ReplacedFork,
    Removed { card: String },
}

pub(crate) enum CaptureQueueImpact {
    None,
    CancelRetired { card: String },
    ChangesCatalog,
}

pub(crate) struct RetainedCaptureTarget {
    pub card: String,
    pub retired: bool,
    pub fork: bool,
}

pub(crate) fn retained_capture_recheck_target(
    db: &Connection,
    game: &str,
    ply: usize,
) -> Result<Option<RetainedCaptureTarget>> {
    Ok(db
        .query_row(
            "SELECT id,retired,game_discovery FROM tactics WHERE game_id=?1 AND game_ply=?2",
            params![game, ply],
            |row| {
                Ok(RetainedCaptureTarget {
                    card: row.get(0)?,
                    retired: row.get(1)?,
                    fork: row.get(2)?,
                })
            },
        )
        .optional()?)
}

/// Check the single occurrence that ordinary capture qualification may change.
pub(crate) fn capture_queue_impact(
    db: &Connection,
    game: &str,
    ply: usize,
    answers: Option<&[String]>,
) -> Result<CaptureQueueImpact> {
    let current = db
        .query_row(
            "SELECT t.id,t.retired,t.game_discovery,c.answers,
                EXISTS(SELECT 1 FROM game_tactic_feedback_pending p WHERE p.card=t.id)
         FROM tactics t JOIN cards c ON c.id=t.id
         WHERE t.game_id=?1 AND t.game_ply=?2",
            params![game, ply],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, bool>(4)?,
                ))
            },
        )
        .optional()?;
    let encoded = answers.map(serde_json::to_string).transpose()?;
    Ok(match (current, encoded) {
        (None, Some(_)) => CaptureQueueImpact::ChangesCatalog,
        (Some((_, _, true, _, _)), Some(_)) => CaptureQueueImpact::ChangesCatalog,
        (Some((_, false, false, _, _)), None) => CaptureQueueImpact::ChangesCatalog,
        (Some((card, true, false, _, _)), None) => CaptureQueueImpact::CancelRetired { card },
        (Some((_, retired, false, current, deferred)), Some(answers))
            if current != answers || retired && deferred =>
        {
            CaptureQueueImpact::ChangesCatalog
        }
        _ => CaptureQueueImpact::None,
    })
}

pub(crate) fn active_game_material(db: &Connection, game: &str, ply: usize) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM tactics WHERE game_id=?1 AND game_ply=?2 AND retired=0
            AND NOT EXISTS(SELECT 1 FROM game_mate_cards WHERE card=tactics.id))",
        params![game, ply],
        |row| row.get(0),
    )?)
}

#[derive(PartialEq, Eq)]
pub(crate) struct RetainedGameMaterial {
    pub card: String,
    pub route: Route,
    pub answers: Vec<String>,
}

const RETAINED_GAME_MATERIAL: &str = "SELECT t.id,
    CASE WHEN octet_length(t.route)<=4096 THEN t.route END,
    CASE WHEN octet_length(c.answers)<=4096 THEN c.answers END
    FROM tactics t JOIN cards c ON c.id=t.id";

type RetainedMaterialRow = (String, String, String);

fn retained_material_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RetainedMaterialRow> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
}

fn decode_retained_material((card, route, answers): RetainedMaterialRow) -> Result<RetainedGameMaterial> {
    Ok(RetainedGameMaterial {
        card,
        route: serde_json::from_str(&route)?,
        answers: serde_json::from_str(&answers)?,
    })
}

/// Enumerate the active game-generated cohort for a stopped benchmark snapshot.
pub(crate) fn benchmark_game_tactic_ids(db: &Connection) -> Result<Vec<String>> {
    const MAX_CARDS: usize = 50_000;
    let mut query = db.prepare(
        "SELECT id FROM tactics WHERE game_id IS NOT NULL AND retired=0 ORDER BY id LIMIT ?1",
    )?;
    let ids = query.query_map([MAX_CARDS + 1], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(ids.len() <= MAX_CARDS, "Benchmark cohort exceeds the inventory bound");
    Ok(ids)
}

/// One bounded Catalog row at a time for the stopped material safety migration.
pub(crate) fn next_retained_game_material(
    db: &Connection,
    after: &str,
) -> Result<Option<RetainedGameMaterial>> {
    db.query_row(
        &format!("{RETAINED_GAME_MATERIAL} WHERE t.id>?1 AND t.game_id IS NOT NULL
                  AND t.retired=0 ORDER BY t.id LIMIT 1"),
        [after],
        retained_material_row,
    )
    .optional()?
    .map(decode_retained_material)
    .transpose()
}

pub(crate) fn retained_game_material(db: &Connection, card: &str) -> Result<RetainedGameMaterial> {
    decode_retained_material(db.query_row(
        &format!("{RETAINED_GAME_MATERIAL} WHERE t.id=?1 AND t.game_id IS NOT NULL"),
        [card],
        retained_material_row,
    )?)
}

pub(crate) fn retired_game_tactic(db: &Connection, card: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM tactics WHERE id=?1 AND retired=1)",
        [card],
        |row| row.get(0),
    )?)
}

pub(crate) fn held_fork_matches(db: &Connection, card: &str, previous: &str) -> Result<bool> {
    let held = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM tactics WHERE id=?1 AND game_discovery=1 AND retired=1)",
        [card],
        |row| row.get::<_, bool>(0),
    )?;
    Ok(held && crate::full_line_store::published_version(db, card)?.as_deref() == Some(previous))
}

/// Withdraw future Study availability. The existing availability projection
/// invalidates Queue work without changing issued Study or game history.
pub(crate) fn retire_unverified_game_tactic(db: &Connection, card: &str) -> Result<()> {
    ensure!(
        db.execute(
            "UPDATE tactics SET retired=1 WHERE id=?1 AND game_id IS NOT NULL AND retired=0",
            [card],
        )? == 1,
        "Expected an active game tactic to retire"
    );
    Ok(())
}

pub(crate) fn defer_game_capture(db: &Connection, card: &str) -> Result<()> {
    db.execute(
        "INSERT INTO game_tactic_feedback_pending VALUES (?1)",
        [card],
    )?;
    Ok(())
}

pub(crate) fn finish_deferred_game_capture(
    db: &Connection,
    card: &str,
    qualified: bool,
) -> Result<()> {
    let was_deferred = db.execute(
        "DELETE FROM game_tactic_feedback_pending WHERE card=?1",
        [card],
    )? == 1;
    if was_deferred && qualified {
        db.execute(
            "UPDATE tactics SET retired=0 WHERE id=?1 AND game_discovery=0",
            [card],
        )?;
    }
    Ok(())
}

pub(crate) fn qualified_capture_is_current(
    db: &Connection,
    card: &str,
    answers: &[String],
) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM tactics t JOIN cards c ON c.id=t.id
         WHERE t.id=?1 AND t.game_discovery=0 AND t.retired=0 AND c.answers=?2)",
        params![card, serde_json::to_string(answers)?],
        |row| row.get(0),
    )?)
}

pub(crate) fn revise_game_fork(
    db: &rusqlite::Transaction<'_>,
    card: &str,
    exercise: &crate::full_line::PublishedExercise,
    label: &str,
) -> Result<()> {
    revise_game_line(db, card, exercise, &exercise.route().moves[..1], label)
}

fn revise_game_line(
    db: &rusqlite::Transaction<'_>,
    card: &str,
    exercise: &crate::full_line::PublishedExercise,
    answers: &[String],
    label: &str,
) -> Result<()> {
    let route = exercise.route();
    let previous = crate::full_line_store::published_version(db, card)?;
    if let Some(previous) = previous {
        crate::full_line_store::publish(db, exercise)?;
        ensure!(
            db.execute(
                "UPDATE lichess_cards SET version=?1 WHERE card=?2 AND puzzle=?3 AND version=?4",
                params![exercise.version(), card, exercise.key(), previous],
            )? == 1,
            "Conflicting retained fork version"
        );
    } else {
        crate::full_line_store::bind_existing_card(db, exercise, card)?;
    }
    db.execute(
        "UPDATE tactics SET route=?2,name=?3 WHERE id=?1",
        params![card, serde_json::to_string(route)?, label],
    )?;
    db.execute(
        "UPDATE cards SET answers=?2,title=?3,title_after_answer=1 WHERE id=?1",
        params![card, serde_json::to_string(answers)?, label],
    )?;
    Ok(())
}

/// Only automatically sourced game cards follow collection membership.
/// Independent removals remain fenced by their own holds.
pub(crate) fn set_game_training_active(db: &Connection, card: &str, active: bool) -> Result<bool> {
    Ok(db.execute(
        "UPDATE tactics SET retired=?2 WHERE id=?1 AND retired<>?2 AND game_id IS NOT NULL
         AND EXISTS(SELECT 1 FROM cards WHERE id=?1 AND personal_editable=0 AND tactic_captured=0)",
        (card, !active),
    )? == 1)
}

pub(crate) fn withdraw_game_material_at(db: &Connection, game: &str, ply: usize) -> Result<bool> {
    Ok(db.execute(
        "UPDATE tactics SET retired=1 WHERE game_id=?1 AND game_ply=?2 AND retired=0
            AND NOT EXISTS(SELECT 1 FROM game_mate_cards WHERE card=tactics.id)",
        params![game, ply],
    )? == 1)
}

fn archive_game_tactic_content(db: &rusqlite::Transaction<'_>, card: &str) -> Result<()> {
    let (published, answers): (Option<String>, String) = db.query_row(
        "SELECT l.version,c.answers FROM cards c LEFT JOIN lichess_cards l ON l.card=c.id WHERE c.id=?1",
        [card],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let version = crate::card_revision::tactic_version(published.as_deref(), &answers);
    db.execute(
        "INSERT INTO archived_game_tactic_content
         SELECT t.id,?2,t.name,t.route,c.title,c.answers,c.title_after_answer
         FROM tactics t JOIN cards c ON c.id=t.id WHERE t.id=?1
         ON CONFLICT DO NOTHING",
        params![card, version],
    )?;
    Ok(())
}

pub(crate) fn publish_game_discovery(
    db: &rusqlite::Transaction<'_>,
    game: &str,
    ply: usize,
    played: &str,
    exercise: &crate::full_line::PublishedExercise,
    answers: &[String],
    label: &str,
) -> Result<()> {
    let plan = prepare_tactic(TacticInput {
        name: label,
        route: exercise.route(),
        answers,
        source: Some((game, ply, played)),
    })?;
    let existing: Option<String> = db
        .query_row(
            "SELECT id FROM tactics WHERE game_id=?1 AND game_ply=?2",
            params![game, ply],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(id) = existing {
        ensure!(id == plan.id, "Conflicting game tactic identity");
        archive_game_tactic_content(db, &id)?;
        clear_game_line_claim(db, &id)?;
        revise_game_line(db, &id, exercise, answers, label)?;
        db.execute(
            "UPDATE tactics SET retired=0,game_discovery=1 WHERE id=?1",
            [&id],
        )?;
    } else {
        let id = apply_tactic(db, &plan)?;
        db.execute("UPDATE tactics SET game_discovery=1 WHERE id=?1", [&id])?;
        db.execute("UPDATE cards SET title_after_answer=1 WHERE id=?1", [&id])?;
        crate::full_line_store::bind_existing_card(db, exercise, &id)?;
    }
    Ok(())
}

pub(crate) fn apply_simple_game_capture(
    tx: &rusqlite::Transaction<'_>,
    game: &str,
    ply: usize,
    fen: &str,
    played: &str,
    answers: &[String],
) -> Result<()> {
    let existing: Option<(String, String, Option<String>)> = tx.query_row(
        "SELECT t.id,c.fen,c.played_move FROM tactics t JOIN cards c ON c.id=t.id
         WHERE t.game_id=?1 AND t.game_ply=?2",
        params![game, ply],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional()?;
    if let Some((card, previous_fen, previous_move)) = existing {
        ensure!(previous_fen == fen && previous_move.as_deref() == Some(played),
            "Published capture position changed");
        replace_game_fork_with_capture(tx, &card, ply, previous_fen, answers)?;
        release_retained_game_tactic(tx, &card)?;
    } else {
        ensure!(matches!(
            qualify_game_tactic(tx, game, ply, fen, played, Some(answers))?,
            GameTacticQualification::Published
        ), "Qualified capture did not publish");
    }
    Ok(())
}

pub(crate) fn replace_game_fork_with_capture(
    db: &rusqlite::Transaction<'_>,
    card: &str,
    ply: usize,
    fen: String,
    answers: &[String],
) -> Result<()> {
    let label = format!("Missed capture · move {}", ply / 2 + 1);
    let route = Route {
        fen,
        moves: vec![answers.first().context("Missing capture answer")?.clone()],
    };
    archive_game_tactic_content(db, card)?;
    clear_game_line_claim(db, card)?;
    db.execute("DELETE FROM lichess_cards WHERE card=?1", [card])?;
    db.execute(
        "UPDATE tactics SET name=?2,route=?3,game_discovery=0 WHERE id=?1",
        params![card, label, serde_json::to_string(&route)?],
    )?;
    db.execute(
        "UPDATE cards SET answers=?2,title=?3 WHERE id=?1",
        params![card, serde_json::to_string(answers)?, label],
    )?;
    Ok(())
}

/// Release an audited game tactic after its replacement or clearance.
pub(crate) fn release_retained_game_tactic(db: &Connection, card: &str) -> Result<()> {
    db.execute(
        "UPDATE tactics SET retired=0 WHERE id=?1 AND retired=1",
        [card],
    )?;
    Ok(())
}

/// Restore only the held fork version this recheck addressed.
pub(crate) fn release_rechecked_fork(
    tx: &rusqlite::Transaction<'_>,
    card: &str,
    previous: &str,
    exercise: &crate::full_line::PublishedExercise,
    label: &str,
) -> Result<bool> {
    if !held_fork_matches(tx, card, previous)? {
        return Ok(false);
    }
    tx.execute("UPDATE tactics SET retired=0 WHERE id=?1", [card])?;
    revise_game_fork(tx, card, exercise, label)?;
    Ok(true)
}

fn occupied_game_tactic(db: &Connection, game: &str, ply: usize) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM tactics WHERE game_id=?1 AND game_ply=?2)",
        params![game, ply],
        |row| row.get(0),
    )?)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum GameLineClass {
    Fork,
    Motif(u16),
}

fn lower_priority_game_line(
    db: &Connection,
    game: &str,
    ply: usize,
) -> Result<Option<(String, Route, u16)>> {
    if crate::db::Database::version(db)? < crate::db::TACTIC_DETECTOR_SCHEMA {
        return Ok(None);
    }
    let row = db.query_row(
        "SELECT t.id,t.route,p.preference FROM tactics t
         JOIN game_line_tactic_publication p ON p.card=t.id
         JOIN lichess_cards l ON l.card=t.id AND l.version=p.version
         WHERE t.game_id=?1 AND t.game_ply=?2 AND t.retired=0",
        params![game, ply],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, u16>(2)?)),
    ).optional()?;
    row.map(|(id, route, preference)| Ok((id, serde_json::from_str(&route)?, preference))).transpose()
}

fn clear_game_line_claim(db: &Connection, card: &str) -> Result<()> {
    if crate::db::Database::version(db)? >= crate::db::TACTIC_DETECTOR_SCHEMA {
        db.execute("DELETE FROM game_line_tactic_publication WHERE card=?1", [card])?;
    }
    Ok(())
}

pub(crate) fn can_publish_game_line(db: &Connection, game: &str, ply: usize) -> Result<bool> {
    Ok(!occupied_game_tactic(db, game, ply)? || lower_priority_game_line(db, game, ply)?.is_some())
}

pub(crate) struct GameLinePublication<'turn, 'db> {
    db: &'turn rusqlite::Transaction<'db>,
    game: &'turn str,
    ply: usize,
    played: &'turn str,
    exercise: &'turn crate::full_line::PublishedExercise,
    label: &'turn str,
    class: GameLineClass,
    replace: Option<String>,
}

/// Decide whether the addressed lesson changes the catalog. The resulting
/// publication holds the same writer transaction until it is applied.
pub(crate) fn plan_game_line_publication<'turn, 'db>(
    db: &'turn rusqlite::Transaction<'db>,
    game: &'turn str,
    ply: usize,
    played: &'turn str,
    exercise: &'turn crate::full_line::PublishedExercise,
    label: &'turn str,
    class: GameLineClass,
) -> Result<Option<GameLinePublication<'turn, 'db>>> {
    let replace = if let Some((card, existing, previous_preference)) =
        lower_priority_game_line(db, game, ply)?
    {
        let route = exercise.route();
        if let GameLineClass::Motif(preference) = class
            && (route.moves.len(), &route.moves, preference)
                >= (existing.moves.len(), &existing.moves, previous_preference)
        {
            return Ok(None);
        }
        Some(card)
    } else {
        if occupied_game_tactic(db, game, ply)? {
            return Ok(None);
        }
        None
    };
    Ok(Some(GameLinePublication {
        db,
        game,
        ply,
        played,
        exercise,
        label,
        class,
        replace,
    }))
}

impl GameLinePublication<'_, '_> {
    pub(crate) fn apply(self) -> Result<()> {
        let Self {
            db,
            game,
            ply,
            played,
            exercise,
            label,
            class,
            replace,
        } = self;
        let route = exercise.route();
        let id = if let Some(card) = replace {
            archive_game_tactic_content(db, &card)?;
            revise_game_line(db, &card, exercise, &route.moves[..1], label)?;
            card
        } else {
            let plan = prepare_tactic(TacticInput {
                name: label,
                route,
                answers: &route.moves[..1],
                source: Some((game, ply, played)),
            })?;
            let id = apply_tactic(db, &plan)?;
            db.execute("UPDATE tactics SET game_discovery=1 WHERE id=?1", [&id])?;
            db.execute("UPDATE cards SET title_after_answer=1 WHERE id=?1", [&id])?;
            crate::full_line_store::bind_existing_card(db, exercise, &id)?;
            id
        };
        match class {
            GameLineClass::Fork => clear_game_line_claim(db, &id)?,
            GameLineClass::Motif(preference) => {
                db.execute(
                    "INSERT INTO game_line_tactic_publication(card,version,preference) VALUES (?1,?2,?3)
                     ON CONFLICT(card) DO UPDATE SET version=excluded.version,preference=excluded.preference",
                    params![id, exercise.version(), preference],
                )?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn publish_game_line(
    db: &rusqlite::Transaction<'_>,
    game: &str,
    ply: usize,
    played: &str,
    exercise: &crate::full_line::PublishedExercise,
    label: &str,
    class: GameLineClass,
) -> Result<bool> {
    let Some(publication) =
        plan_game_line_publication(db, game, ply, played, exercise, label, class)?
    else {
        return Ok(false);
    };
    publication.apply()?;
    Ok(true)
}

/// Apply already-qualified catalog content. The caller routes any addressed
/// lifecycle effects through their owners before accepting the qualification.
pub fn qualify_game_tactic(
    db: &rusqlite::Transaction<'_>,
    game: &str,
    ply: usize,
    fen: &str,
    played: &str,
    answers: Option<&[String]>,
) -> Result<GameTacticQualification> {
    let existing = db
        .query_row(
            "SELECT t.id,c.fen,c.played_move,c.answers,t.game_discovery FROM tactics t JOIN cards c ON c.id=t.id
         WHERE t.game_id=?1 AND t.game_ply=?2",
            params![game, ply],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, bool>(4)?,
                ))
            },
        )
        .optional()?;
    let prepared = answers
        .map(|answers| {
            let route = Route {
                fen: fen.to_owned(),
                moves: vec![answers.first().context("Missing capture answer")?.clone()],
            };
            let mut plan = prepare_tactic(TacticInput {
                name: &format!("Missed capture · move {}", ply / 2 + 1),
                route: &route,
                answers,
                source: Some((game, ply, played)),
            })?;
            let mut canonical: Vec<String> = serde_json::from_str(&plan.answers)?;
            let preferred = canonical
                .binary_search(&route.moves[0])
                .ok()
                .context("Noncanonical capture root")?;
            canonical[..=preferred].rotate_right(1);
            ensure!(answers == canonical, "Noncanonical capture answer set");
            plan.answers = serde_json::to_string(answers)?;
            Ok::<_, anyhow::Error>(plan)
        })
        .transpose()?;
    let Some((id, saved_fen, saved_played, saved_answers, discovery)) = existing else {
        if let Some(plan) = prepared {
            apply_tactic(db, &plan)?;
            return Ok(GameTacticQualification::Published);
        }
        return Ok(GameTacticQualification::Absent);
    };
    ensure!(
        fen == saved_fen && played == saved_played,
        "Published tactic position changed"
    );
    if discovery {
        let Some(answers) = answers else {
            return Ok(GameTacticQualification::Absent);
        };
        replace_game_fork_with_capture(db, &id, ply, saved_fen, answers)?;
        db.execute("UPDATE tactics SET retired=0 WHERE id=?1", [&id])?;
        return Ok(GameTacticQualification::ReplacedFork);
    }
    let Some(plan) = prepared else {
        db.execute("UPDATE tactics SET retired=1 WHERE id=?1", [&id])?;
        return Ok(GameTacticQualification::Removed { card: id });
    };
    if saved_answers == plan.answers {
        return Ok(GameTacticQualification::Kept);
    }
    let answers = answers.context("Missing capture answers")?;
    if let [answer] = answers {
        let original: Vec<String> = serde_json::from_str(&saved_answers)?;
        ensure!(
            original.contains(answer),
            "Published tactic candidates changed"
        );
    } else {
        archive_game_tactic_content(db, &id)?;
    }
    if crate::full_line_store::published_version(db, &id)?.is_some() {
        let key = crate::full_line_store::current_game_exercise_key(db, &id)?;
        let (namespace, local) = key.split_once(':').context("Invalid game exercise key")?;
        let exercise = crate::full_line::PublishedExercise::from_source(
            namespace, local, chess::id(&["retained-capture", &plan.answers]),
            Route { fen: fen.to_owned(), moves: vec![answers[0].clone()] },
        )?.with_branches(answers.iter().map(|movement| crate::full_line::Branch {
            moves: vec![movement.clone()], endings: vec![], checkmate_finish: false,
        }).collect())?;
        revise_game_line(db, &id, &exercise, answers, "Hanging piece")?;
    } else {
        db.execute("UPDATE tactics SET route=?2 WHERE id=?1", params![id, plan.route])?;
        db.execute("UPDATE cards SET answers=?2 WHERE id=?1", params![id, plan.answers])?;
    }
    Ok(if answers.len() == 1 {
        GameTacticQualification::Narrowed
    } else {
        GameTacticQualification::Revised
    })
}

/// Interpret the existing single-active-reply policy for Games. Missing or
/// damaged authored data cannot turn into a successful comparison.
pub fn comparison_reply_at(
    db: &Connection,
    position: &str,
    repertoire: &str,
    color: &str,
) -> Result<AuthoredReply> {
    let mut q = db.prepare_cached(
        "SELECT answer_version,quarantined,answers FROM current_opening_cards
         WHERE repertoire_id=?1 AND position_id=?2
           AND color=?3 ORDER BY quarantined LIMIT 1",
    )?;
    let row = q
        .query_row((repertoire, position, color), |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, bool>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .optional()?;
    Ok(match row {
        None => AuthoredReply::Missing,
        Some((_, true, _)) => AuthoredReply::Conflict,
        Some((Some(version), false, answers)) if !version.is_empty() => {
            match serde_json::from_str::<[String; 1]>(&answers) {
                Ok([uci]) => AuthoredReply::Expected { uci, version },
                Err(_) => AuthoredReply::Unusable,
            }
        }
        Some(_) => AuthoredReply::Unusable,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_label_seeks_only_a_bounded_covering_index() -> Result<()> {
        let directory = tempfile::tempdir()?;
        for source in [51, 52, 53, 120, 121, crate::db::SCHEMA] {
            let database = directory.path().join(format!("labels-{source}.sqlite3"));
            let db = if source == crate::db::SCHEMA {
                crate::db::Database::init(&database)?
            } else {
                crate::db::Database::predecessor(&database, source)?
            };
            for id in ["a", "b"] {
                db.execute(
                    "INSERT INTO opening_catalog_head(repertoire,color,generation) VALUES(?1,'black',0)",
                    [id],
                )?;
            }
            let permitted = "é".repeat(2048);
            let oversized = "é".repeat(2 * 1024 * 1024);
            let long_id = "-".repeat(257);
            for (id, color, label) in [
                ("a", "black", permitted.as_str()),
                ("b", "black", oversized.as_str()),
                ("c", "white", "Italian"),
                (long_id.as_str(), "black", "long historical key"),
                ("color", "other", "historical unknown side"),
            ] {
                db.execute(
                    "INSERT INTO repertoire_choices(repertoire_id,color,example_line) VALUES(?1,?2,?3)",
                    (id, color, label),
                )?;
            }
            drop(db);
            if source < crate::db::SCHEMA {
                crate::db::Database::migrate_games(&database)?;
                crate::db::Database::migrate_games(&database)?;
            }
            let db = crate::db::Database::read(&database)?;
            assert_eq!(crate::db::Database::version(&db)?, crate::db::SCHEMA);
            let projections: i64 = db.query_row(
                "SELECT count(*) FROM sqlite_schema WHERE type IN ('view','trigger')
                 AND (sql LIKE '%study_label%' OR sql LIKE '%issued_repertoire_label%')",
                [], |row| row.get(0),
            )?;
            assert_eq!(projections, 0, "historical display columns must be inert");
            assert_eq!(repertoire_label(&db, "a", "black")?, Some(permitted));
            assert_eq!(repertoire_label(&db, "b", "black")?, None);
            assert_eq!(
                repertoire_label(&db, "c", "white")?.as_deref(),
                Some("Italian")
            );
            assert_eq!(repertoire_label(&db, "missing", "white")?, None);
            assert_eq!(repertoire_label(&db, &long_id, "black")?, None);
            assert_eq!(repertoire_label(&db, "color", "other")?, None);
            let retained: String = db.query_row(
                "SELECT example_line FROM repertoire_choices WHERE repertoire_id='b' AND color='black'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(retained, oversized, "migration only adds the index");

            let root: i32 = db.query_row(
                "SELECT rootpage FROM sqlite_schema WHERE name='study_repertoire_label'",
                [],
                |row| row.get(0),
            )?;
            let mut statement = db.prepare(&format!("EXPLAIN {STUDY_REPERTOIRE_LABEL}"))?;
            let opened = statement
                .query_map(("a", "black"), |row| {
                    Ok((row.get::<_, String>(1)?, row.get::<_, i32>(3)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
                .into_iter()
                .filter_map(|(opcode, p2)| (opcode == "OpenRead").then_some(p2))
                .collect::<Vec<_>>();
            assert_eq!(opened, [root], "the real query must not open the raw table");
            assert_eq!(
                db.pragma_query_value(None, "integrity_check", |row| row.get::<_, String>(0))?,
                "ok"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn opening_save_explains_reply_conflicts_by_source() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("openings.sqlite3");
        let db = crate::db::Database::init(&database)?;
        let observer = crate::db::Database::read(&database)?;
        let data_version =
            || observer.pragma_query_value(None, "data_version", |row| row.get::<_, u64>(0));
        let runtime = std::sync::Arc::new(crate::Runtime::new(
            database,
            crate::writer::Writer::start(db, None)?,
            None,
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server = tokio::spawn(
            axum::serve(listener, crate::router(directory.path(), port, runtime)).into_future(),
        );
        let result = async {
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(3))
                .build()?;
            let endpoint = format!("http://127.0.0.1:{port}/api/openings");
            let post = |body: serde_json::Value| client.post(&endpoint).json(&body).send();
            let mut draft = serde_json::json!({
                "name": "Return to the starting position",
                "color": "white",
                "route": {"fen": "", "moves": ["g1f3", "g8f6", "f3g1", "f6g8", "e2e4"]},
                "destination": {"kind": "new"}
            });
            let before = data_version()?;
            let conflict = post(draft.clone()).await?;
            assert_eq!(conflict.status(), reqwest::StatusCode::CONFLICT);
            let conflict: serde_json::Value = conflict.json().await?;
            assert_eq!(conflict["code"], "opening_reply_conflict");
            assert_eq!(
                conflict["error"],
                "Move 3 returns to a position where this line played Nf3. This move proposes e4."
            );
            assert!(conflict.get("replies").is_none());
            assert_eq!(data_version()?, before);

            let saved: serde_json::Value = post(serde_json::json!({
                "name": "Saved repertoire",
                "color": "white",
                "route": {"fen": "", "moves": ["e2e4"]},
                "destination": {"kind": "new"}
            }))
            .await?
            .error_for_status()?
            .json()
            .await?;
            draft["destination"] =
                serde_json::json!({"kind": "existing", "repertoire_id": saved["id"]});
            let before = data_version()?;
            let conflict = post(draft).await?;
            assert_eq!(conflict.status(), reqwest::StatusCode::CONFLICT);
            let conflict: serde_json::Value = conflict.json().await?;
            assert_eq!(conflict["code"], "opening_reply_conflict");
            assert_eq!(
                conflict["replies"],
                serde_json::json!({"saved": "e4", "proposed": "Nf3"})
            );
            assert_eq!(data_version()?, before);
            Ok(())
        }
        .await;
        server.abort();
        result
    }

    #[test]
    fn opening_replay_uses_canonical_moves_and_preserves_the_saved_title() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let db = crate::db::Database::init(&directory.path().join("openings"))?;
        let opening = |name: &str, castle: &str, start_at| OpeningInput {
            name: name.into(),
            color: "white".into(),
            route: Route {
                fen: "r3k2r/8/8/8/8/8/8/R3K2R w KQkq - 0 1".into(),
                moves: vec![castle.into(), "e8c8".into(), "f1c1".into()],
            },
            start_at,
        };
        let id = save_opening(&db, &opening("First", "e1g1", 0), None)?;
        let writes = db.total_changes();
        assert_eq!(save_opening(&db, &opening("First", "e1h1", 0), None)?, id);
        assert_eq!(
            save_opening(&db, &opening("Later title", "e1h1", 0), Some(&id))?,
            id
        );
        assert_eq!(db.total_changes(), writes);
        let saved = openings(&db, "")?;
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].name, "First");
        assert_eq!(saved[0].route.moves[0], "e1g1");

        let other_line = save_opening(&db, &opening("From ply 2", "e1h1", 2), Some(&id))?;
        assert_ne!(other_line, id);
        let independent = save_opening(&db, &opening("A separate repertoire", "e1h1", 0), None)?;
        assert_ne!(independent, id);
        assert_eq!(branch_repertoire(&db, &other_line, "white")?, id);
        assert_eq!(branch_repertoire(&db, &independent, "white")?, independent);
        Ok(())
    }

    #[tokio::test]
    async fn personal_tactics_page_skips_both_retired_and_game_rows() -> Result<()> {
        use axum::{ServiceExt, body::Body, http::{Request, StatusCode}};
        use std::sync::Arc;

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("personal-tactics");
        let db = crate::db::Database::init(&path)?;
        db.execute_batch(
            r#"WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<10000)
             INSERT INTO tactics(id,name,route,retired,game_id,game_ply)
             SELECT printf('a%05d',i),'Past','{"fen":"","moves":[]}',0,printf('game%05d',i),0 FROM n
             UNION ALL SELECT printf('b%05d',i),'Retired','{"fen":"","moves":[]}',1,NULL,NULL FROM n;
             INSERT INTO tactics(id,name,route) VALUES('c','Personal','{"fen":"","moves":[]}');"#,
        )?;
        db.progress_handler(256, Some(|| true));
        let page = personal_tactics(&db, "")?;
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].id, "c");
        db.progress_handler(0, None::<fn() -> bool>);
        assert_eq!(tactics(&db, "a09999")?[0].source_game.as_deref(), Some("game10000"));

        let writer = crate::writer::Writer::start(db, None)?;
        let app = Arc::new(crate::application::Runtime::new(path, writer, None));
        let routes = crate::router(directory.path(), 0, app);
        let request = |uri| {
            Request::builder().uri(uri).header("host", "127.0.0.1:0").body(Body::empty())
        };
        async fn send<S>(mut routes: S, request: Request<Body>) -> Result<axum::response::Response>
        where
            S: ServiceExt<Request<Body>, Response = axum::response::Response, Error = std::convert::Infallible>,
        {
            Ok(routes.call(request).await?)
        }
        let reply = send(routes.clone(), request("/api/tactics")?).await?;
        assert_eq!(reply.status(), StatusCode::OK);
        let body = axum::body::to_bytes(reply.into_body(), 16_384).await?;
        let rows: serde_json::Value = serde_json::from_slice(&body)?;
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["id"], "c");
        let reply = send(routes, request("/api/tactics/library")?).await?;
        assert_eq!(reply.status(), StatusCode::NOT_FOUND);
        Ok(())
    }

    #[test]
    fn tactics_pages_skip_retired_ids_using_the_filtered_index() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let db = crate::db::Database::init(&directory.path().join("tactics"))?;
        let route = serde_json::to_string(&Route {
            fen: "".into(),
            moves: vec!["e2e4".into()],
        })?;
        db.execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<10000)
             INSERT INTO tactics(id,name,route,retired) SELECT printf('a%05d',i),'Old',?1,1 FROM n",
            [&route],
        )?;
        db.execute(
            "INSERT INTO tactics(id,name,route) VALUES ('b','New',?1)",
            [&route],
        )?;
        db.progress_handler(256, Some(|| true));
        let page = tactics(&db, "")?;
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].id, "b");
        assert!(tactics(&db, "b")?.is_empty());
        Ok(())
    }
}

/// The latest accepted verdict, including a verdict with no published content.
pub(crate) fn material_verdict_revision(
    db: &rusqlite::Connection,
    game: &str,
    ply: usize,
) -> anyhow::Result<i64> {
    if crate::db::Database::version(db)? < crate::db::GAME_MATERIAL_VERDICT_SCHEMA {
        return Ok(0);
    }
    Ok(db.query_row(
        "SELECT coalesce((SELECT revision FROM catalog_game_material_verdicts WHERE game_id=?1 AND ply=?2), 0)",
        rusqlite::params![game, ply],
        |row| row.get(0),
    )?)
}

pub(crate) fn accept_material_verdict(
    tx: &rusqlite::Transaction<'_>,
    game: &str,
    ply: usize,
    revision: i64,
) -> anyhow::Result<()> {
    tx.execute(
        "INSERT INTO catalog_game_material_verdicts(game_id,ply,revision) VALUES(?1,?2,?3)
         ON CONFLICT(game_id,ply) DO UPDATE SET revision=excluded.revision
         WHERE excluded.revision>revision",
        rusqlite::params![game, ply, revision],
    )?;
    Ok(())
}

pub(crate) fn extend_game_puzzle_recency(
    db: &Connection, card: &str, day: Option<chrono::NaiveDate>,
) -> Result<()> {
    db.execute(
        "INSERT INTO game_puzzle_day VALUES(?1,?2)
         ON CONFLICT(card) DO UPDATE SET played_day=excluded.played_day
         WHERE excluded.played_day IS NOT NULL AND
            (played_day IS NULL OR excluded.played_day>played_day)",
        (card, day.map(|day| day.to_string())),
    )?;
    Ok(())
}

/// A Spar report may claim a different saved reply only from one current,
/// unheld, non-retired published card at the addressed position.
pub(crate) fn spar_comparison_reply_at(
    db: &Connection, position: &str, repertoire: &str, color: &str,
) -> Result<AuthoredReply> {
    let mut query = db.prepare_cached(
        "SELECT answer_version,quarantined,retired,answers FROM current_opening_cards
         WHERE repertoire_id=?1 AND position_id=?2 AND color=?3 LIMIT 2",
    )?;
    let mut rows = query.query((repertoire,position,color))?;
    let Some(row) = rows.next()? else { return Ok(AuthoredReply::Missing); };
    let version: Option<String> = row.get(0)?;
    let held: bool = row.get(1)?;
    let retired: bool = row.get(2)?;
    let answers: String = row.get(3)?;
    if held || retired || rows.next()?.is_some() {
        return Ok(AuthoredReply::Conflict);
    }
    Ok(match (version,serde_json::from_str::<[String;1]>(&answers)) {
        (Some(version),Ok([uci])) if !version.is_empty() => AuthoredReply::Expected{uci,version},
        _ => AuthoredReply::Unusable,
    })
}
