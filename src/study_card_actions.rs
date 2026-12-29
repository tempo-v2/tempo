//! Application composition for user-directed management of one issued card.
use crate::{
    card_revision::{opening_version, tactic_version},
    catalog, chess, db, full_line_store, learning, opening_line, queue_store,
    study::{self, ActivityAddress, Conflict, IssuedCard},
    study_disclosure::{blind_positions, withheld_opening_positions}, study_marks, study_store,
    tactic_capture, tactic_import,
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior::Immediate};
use serde::{Deserialize, Serialize};

#[derive(Debug)]
pub(crate) enum Rejected {
    Invalid,
    Unavailable,
    Stale,
    Blind(ActivityAddress, Option<String>),
    StaleDay,
}
impl Rejected {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::Invalid => "invalid_card_action",
            Self::Unavailable => "card_action_unavailable",
            Self::Stale => "stale_card_version",
            Self::Blind(..) => "card_answer_hidden",
            Self::StaleDay => "stale_study_day",
        }
    }
}
impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Invalid => "Check the card action and its input.",
            Self::Unavailable => "This action is unavailable for this card.",
            Self::Stale => "The card changed. Reopen it before making changes.",
            Self::Blind(..) => "Opening this card reveals the answer to the current exercise.",
            Self::StaleDay => "The Study day changed. Reload the card before burying it.",
        })
    }
}
impl std::error::Error for Rejected {}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Command {
    pub dataset: String,
    pub request: String,
    pub action: Action,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Action {
    Bury {
        activity: ActivityAddress,
        day: String,
    },
    Mark {
        activity: ActivityAddress,
    },
    Edit {
        activity: ActivityAddress,
        confirm: bool,
    },
    Review {
        mark: i64,
        activity: ActivityAddress,
        authorization: String,
    },
    OpenAuthoring {
        target: CardKey,
        activity: ActivityAddress,
        authorization: String,
    },
    Done {
        mark: i64,
    },
    Annotate {
        target: CardKey,
        revision: i64,
        notes: Notes,
    },
    RemoveTactic {
        target: CardKey,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CardKey {
    pub card: String,
    pub version: String,
}

impl CardKey {
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.card.is_empty()
                && self.card.len() <= 128
                && !self.version.is_empty()
                && self.version.len() <= 160,
            Rejected::Invalid
        );
        Ok(())
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Notes {
    explanation: String,
    annotation: String,
    shapes: Vec<Shape>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Shape {
    ply: usize,
    orig: String,
    dest: Option<String>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Receipt {
    Buried { until: String },
    Marked,
    Editor { target: CardKey, card_kind: String },
    Review,
    Done,
    Annotated { revision: i64 },
    Removed,
    Renamed { target: CardKey },
    Replaced { target: CardKey },
}

fn address(issued: &IssuedCard) -> CardKey {
    CardKey {
        card: issued.card.clone(),
        version: issued.version.clone(),
    }
}

fn current(
    db: &Connection,
    expected: Option<&ActivityAddress>,
    now: i64,
) -> Result<Option<IssuedCard>> {
    let anchor = match expected {
        Some(ActivityAddress::Opening { run, revision }) => Some((*run, *revision)),
        _ => None,
    };
    let opening = opening_line::card_controls(db, anchor, now)?;
    let issued = match opening {
        Some(issued) => Some(issued),
        None => study_store::card_controls(db)?,
    };
    ensure!(
        expected.is_none()
            || issued
                .as_ref()
                .is_some_and(|issued| Some(&issued.address) == expected),
        Conflict::Attempt
    );
    Ok(issued)
}

fn current_tactic_to_close(db: &Connection, target: &CardKey) -> Result<Option<IssuedCard>> {
    if !study_store::targets_card(db, &target.card)? {
        return Ok(None);
    }
    let issued = study_store::card_controls(db)?.ok_or(Conflict::Attempt)?;
    if !issued.shown {
        return Err(disclosure_required(db, target, issued.address, "authoring")?.into());
    }
    Ok(Some(issued))
}

// This token binds the confirmed route disclosure to the one validated
// authored version and active activity. Accepted commands replay by receipt
// even after restart. An unaccepted token from an earlier process must reload.
fn authorization(
    db: &Connection,
    target: &CardKey,
    activity: &ActivityAddress,
    surface: &str,
) -> Result<String> {
    static KEY: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    let encoded = serde_json::to_vec(&(db::dataset(db)?, target, activity, surface))?;
    Ok(blake3::keyed_hash(KEY.get_or_init(rand::random), &encoded)
        .to_hex()
        .to_string())
}

fn disclosure_required(
    db: &Connection,
    target: &CardKey,
    activity: ActivityAddress,
    surface: &str,
) -> Result<Rejected> {
    let token = authorization(db, target, &activity, surface)?;
    Ok(Rejected::Blind(activity, Some(token)))
}

fn check_tactic_edit_disclosure(
    db: &Connection,
    target: &CardKey,
    route_positions: &[String],
    now: i64,
) -> Result<()> {
    if let Some((activity, hidden)) = blind_positions(db, now)?
        && hidden
            .iter()
            .any(|position| route_positions.contains(position))
    {
        return Err(disclosure_required(db, target, activity, "authoring")?.into());
    }
    Ok(())
}

fn check_disclosure<'a>(
    db: &Connection,
    target: &CardKey,
    surface: &str,
    routes: impl IntoIterator<Item = &'a chess::Route>,
    stopped: &dyn Fn() -> bool,
) -> Result<()> {
    let Some((activity, positions)) = blind_positions(db, chrono::Utc::now().timestamp())? else {
        return Ok(());
    };
    for route in routes {
        if chess::route_crosses_positions(route, &positions, &|| {
            ensure!(!stopped(), crate::optional_read::Unavailable);
            Ok(())
        })? {
            return Err(disclosure_required(db, target, activity, surface)?.into());
        }
    }
    Ok(())
}

fn confirm_authoring(
    db: &Connection,
    target: &CardKey,
    activity: &ActivityAddress,
    token: &str,
    surface: &str,
    now: i64,
) -> Result<()> {
    ensure!(
        token == authorization(db, target, activity, surface)?,
        Rejected::Stale
    );
    if let Some(issued) = current(db, None, now)?.filter(|issued| !issued.shown) {
        ensure!(issued.address == *activity, Conflict::Attempt);
        close(db, &issued, now)?;
    }
    Ok(())
}

fn close(db: &Connection, issued: &IssuedCard, now: i64) -> Result<()> {
    match issued.address {
        ActivityAddress::Contrast { .. } => return Err(Conflict::Attempt.into()),
        ActivityAddress::Opening { run, .. } => opening_line::close_card_controls(db, run)?,
        ActivityAddress::Tactic { attempt, .. } => study_store::close_card_controls(db, attempt)?,
    }
    if let Some(work) = issued.work {
        queue_store::finish(db, work, false, now)?;
    }
    Ok(())
}

#[derive(Serialize)]
pub(crate) struct Item {
    pub target: CardKey,
    title: String,
    kind: String,
    editable: bool,
}

fn metadata(db: &Connection, card: &str) -> Result<Option<Item>> {
    let Some(basis) = catalog::card_editor_basis(db, card)? else {
        return Ok(None);
    };
    let version = match basis.opening {
        Some((epoch, answer)) => opening_version(epoch, &answer),
        None => tactic_version(
            full_line_store::published_version(db, card)?.as_deref(),
            &basis.answers,
        ),
    };
    let editable = basis.kind == "opening" || basis.personal_tactic;
    Ok(Some(Item {
        target: CardKey {
            card: card.to_owned(),
            version,
        },
        title: basis.title,
        kind: basis.kind,
        editable,
    }))
}

fn require_version(db: &Connection, target: &CardKey) -> Result<Item> {
    target.validate()?;
    metadata(db, &target.card)?
        .filter(|item| item.target == *target)
        .ok_or(Rejected::Stale.into())
}

pub(crate) fn locate_opening(
    db: &mut Connection,
    input: crate::opening_edit::Locate,
) -> Result<crate::opening_edit::Located> {
    let tx = db.transaction()?;
    let card = input.card.clone();
    let located = crate::opening_edit::locate(&tx, input)?;
    if let crate::opening_edit::Located::Editable { route, .. } = &located {
        let target = metadata(&tx, &card)?.ok_or(Rejected::Stale)?.target;
        check_disclosure(&tx, &target, "authoring", [route], &|| false)?;
    }
    Ok(located)
}

pub(crate) fn preview_opening_removal(
    db: &mut Connection,
    input: crate::opening_reply_edit::RemoveQuery,
    stopped: &dyn Fn() -> bool,
) -> Result<crate::opening_reply_edit::RemovalPreview> {
    let tx = db.transaction()?;
    study::check_dataset(Some(&input.dataset), &db::dataset(&tx)?)?;
    let target = CardKey {
        card: input.card.clone(),
        version: input.version.clone(),
    };
    let preview = crate::opening_reply_edit::preview_removal(&tx, input, stopped)?;
    check_disclosure(
        &tx,
        &target,
        "authoring",
        preview.affected.iter().map(|impact| &impact.route),
        stopped,
    )?;
    Ok(preview)
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum OpeningReplacementPreview {
    Ready { basis: String, affected: Vec<crate::opening_reply_edit::RemovedContinuation> },
    Blind,
}

pub(crate) fn preview_opening_replacement(
    db: &mut Connection,
    input: crate::opening_reply_edit::ReplaceReply,
    stopped: &dyn Fn() -> bool,
) -> Result<OpeningReplacementPreview> {
    let tx = db.transaction()?;
    let selection = input.selection(&tx)?;
    let hidden = withheld_opening_positions(&tx)?;
    let check = || {
        ensure!(!stopped(), crate::optional_read::Unavailable);
        Ok(())
    };
    if !hidden.is_empty() && chess::route_crosses_positions(&selection.route, &hidden, &check)? {
        return Ok(OpeningReplacementPreview::Blind);
    }
    let plan = input.prepare_selected(&tx, selection, &check)?;
    if hidden.iter().any(|position| plan.affected_positions.contains(position)) {
        return Ok(OpeningReplacementPreview::Blind);
    }
    Ok(OpeningReplacementPreview::Ready { basis: input.preview_basis(&plan), affected: plan.impact })
}

fn validate_identity(db: &Connection, dataset: &str, request: &str) -> Result<()> {
    ensure!(
        dataset.len() <= 128
            && request.len() == 36
            && request.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'),
        Rejected::Invalid
    );
    Ok(study::check_dataset(Some(dataset), &db::dataset(db)?)?)
}

fn replay(db: &Connection, request: &str, encoded: &str) -> Result<Option<Receipt>> {
    let existing = db
        .query_row(
            "SELECT command,receipt FROM study_card_action_receipts WHERE request=?1",
            [request],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?;
    let Some((original, receipt)) = existing else {
        return Ok(None);
    };
    ensure!(encoded == original, Conflict::Submission);
    Ok(Some(serde_json::from_str(&receipt)?))
}

fn remember(db: &Connection, request: &str, encoded: &str, reply: &Receipt) -> Result<()> {
    db.execute(
        "INSERT INTO study_card_action_receipts VALUES (?1,?2,?3)",
        (request, encoded, serde_json::to_string(reply)?),
    )?;
    Ok(())
}

pub(crate) fn apply(db: &mut Connection, command: Command) -> Result<Receipt> {
    apply_at(db, command, chrono::Utc::now().timestamp())
}

fn apply_at(db: &mut Connection, command: Command, now: i64) -> Result<Receipt> {
    let tx = db.transaction_with_behavior(Immediate)?;
    validate_identity(&tx, &command.dataset, &command.request)?;
    let encoded = serde_json::to_string(&command)?;
    if let Some(receipt) = replay(&tx, &command.request, &encoded)? {
        return Ok(receipt);
    }
    let reply = match &command.action {
        Action::Mark { activity } => {
            let target = match activity {
                ActivityAddress::Contrast { .. } => None,
                ActivityAddress::Opening { run, revision } => {
                    opening_line::mark_address(&tx, *run, *revision)?
                }
                ActivityAddress::Tactic {
                    attempt,
                    play,
                    step,
                    ..
                } => study_store::mark_address(&tx, *attempt, *play, *step)?,
            };
            let (card, version) = target.ok_or(Conflict::Attempt)?;
            study_marks::mark(&tx, &card, &version)?;
            Receipt::Marked
        }
        Action::Bury { activity, day } => {
            ensure!(*day == learning::day_at(now)?, Rejected::StaleDay);
            let issued = current(&tx, Some(activity), now)?.ok_or(Conflict::Attempt)?;
            ensure!(
                issued
                    .opening_day
                    .as_ref()
                    .is_none_or(|issued_day| issued_day == day),
                Rejected::StaleDay
            );
            let (_, until) = learning::next_study_day(now)?;
            close(&tx, &issued, now)?;
            queue_store::hold_card(&tx, &issued.card, issued.kind, Some(&until))?;
            Receipt::Buried { until }
        }
        Action::Edit { activity, confirm } => {
            let issued = current(&tx, Some(activity), now)?.ok_or(Conflict::Attempt)?;
            let target = address(&issued);
            let item = require_version(&tx, &target)?;
            ensure!(item.editable, Rejected::Unavailable);
            if !issued.shown {
                ensure!(*confirm, Rejected::Blind(issued.address.clone(), None));
                close(&tx, &issued, now)?;
            }
            Receipt::Editor {
                target,
                card_kind: item.kind,
            }
        }
        Action::Review {
            mark,
            activity,
            authorization,
        } => {
            let target = marked_target(&tx, *mark)?.ok_or(Rejected::Stale)?;
            require_version(&tx, &target)?;
            confirm_authoring(&tx, &target, activity, authorization, "marked", now)?;
            Receipt::Review
        }
        Action::OpenAuthoring {
            target,
            activity,
            authorization,
        } => {
            let item = require_version(&tx, target)?;
            // Nonpersonal tactics can request this token only from a refused removal.
            ensure!(
                item.editable || item.kind == "tactic",
                Rejected::Unavailable
            );
            confirm_authoring(&tx, target, activity, authorization, "authoring", now)?;
            Receipt::Review
        }
        Action::Done { mark } => {
            if let Some(target) = marked_target(&tx, *mark)? {
                study_marks::unmark(&tx, &target.card, &target.version)?;
            }
            Receipt::Done
        }
        Action::Annotate {
            target,
            revision,
            notes,
        } => {
            let item = require_version(&tx, target)?;
            let route = route_for(&tx, &item)?;
            validate_notes(notes, &route)?;
            let saved = read_notes(&tx, target)?;
            ensure!(*revision == saved.revision, Rejected::Stale);
            let revision = saved.revision + 1;
            tx.execute(
                "INSERT INTO study_card_annotations VALUES(?1,?2,?3,?4)
                 ON CONFLICT(card,version) DO UPDATE SET revision=excluded.revision,notes=excluded.notes",
                (&target.card, &target.version, revision, serde_json::to_string(notes)?),
            )?;
            Receipt::Annotated { revision }
        }
        Action::RemoveTactic { target } => {
            let item = require_version(&tx, target)?;
            ensure!(item.kind == "tactic", Rejected::Unavailable);
            if let Some(issued) = current_tactic_to_close(&tx, target)? {
                close(&tx, &issued, now)?;
            }
            if item.editable {
                catalog::retire_authored_tactic(&tx, &target.card)?;
                queue_store::cancel(&tx, &target.card)?;
            } else {
                queue_store::hold_card(&tx, &target.card, "tactic", None)?;
                queue_store::cancel(&tx, &target.card)?;
            }
            study_marks::unmark(&tx, &target.card, &target.version)?;
            Receipt::Removed
        }
    };
    remember(&tx, &command.request, &encoded, &reply)?;
    tx.commit()?;
    Ok(reply)
}

fn validate_notes(notes: &Notes, route: &chess::Route) -> Result<()> {
    let square = |text: &str| {
        let bytes = text.as_bytes();
        bytes.len() == 2 && (b'a'..=b'h').contains(&bytes[0]) && (b'1'..=b'8').contains(&bytes[1])
    };
    ensure!(
        notes.explanation.len() <= 4096
            && notes.annotation.len() <= 4096
            && notes.shapes.len() <= 32
            && notes
                .shapes
                .iter()
                .all(|shape| shape.ply <= route.moves.len()
                    && square(&shape.orig)
                    && shape
                        .dest
                        .as_deref()
                        .is_none_or(|dest| square(dest) && dest != shape.orig)),
        Rejected::Invalid
    );
    Ok(())
}

#[derive(Serialize)]
pub(crate) struct SavedNotes {
    revision: i64,
    notes: Notes,
}

fn read_notes(db: &Connection, target: &CardKey) -> Result<SavedNotes> {
    let row = db
        .query_row(
            "SELECT revision,notes FROM study_card_annotations WHERE card=?1 AND version=?2",
            (&target.card, &target.version),
            |r| Ok((r.get(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?;
    match row {
        Some((revision, notes)) => Ok(SavedNotes {
            revision,
            notes: serde_json::from_str(&notes)?,
        }),
        None => Ok(SavedNotes {
            revision: 0,
            notes: Notes::default(),
        }),
    }
}

#[derive(Deserialize)]
pub(crate) struct PageQuery {
    dataset: String,
    before: Option<i64>,
}

#[derive(Serialize)]
pub(crate) struct Marked {
    id: i64,
    title: String,
    current: bool,
}

pub(crate) fn list(db: &mut Connection, query: PageQuery) -> Result<Vec<Marked>> {
    let tx = db.transaction()?;
    study::check_dataset(Some(&query.dataset), &db::dataset(&tx)?)?;
    let mut page = tx.prepare(
        "SELECT m.id,m.card,m.version,CASE WHEN c.title_after_answer=0 THEN substr(c.title,1,256) ELSE 'Tactic' END FROM study_card_marks m
        JOIN cards c ON c.id=m.card WHERE m.id<?1 ORDER BY m.id DESC LIMIT 30",
    )?;
    let mut rows = page.query([query.before.unwrap_or(i64::MAX)])?;
    let mut items = Vec::new();
    while let Some(row) = rows.next()? {
        let target = CardKey {
            card: row.get(1)?,
            version: row.get(2)?,
        };
        let current = metadata(&tx, &target.card)?.is_some_and(|item| item.target == target);
        items.push(Marked {
            id: row.get(0)?,
            title: row.get(3)?,
            current,
        });
    }
    Ok(items)
}

fn marked_target(db: &Connection, mark: i64) -> Result<Option<CardKey>> {
    Ok(db
        .query_row(
            "SELECT card,version FROM study_card_marks WHERE id=?1",
            [mark],
            |row| {
                Ok(CardKey {
                    card: row.get(0)?,
                    version: row.get(1)?,
                })
            },
        )
        .optional()?)
}

#[derive(Deserialize)]
pub(crate) struct DetailQuery {
    dataset: String,
    mark: Option<i64>,
    card: Option<String>,
    version: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct Detail {
    #[serde(flatten)]
    item: Item,
    route: chess::Route,
    saved_notes: Option<SavedNotes>,
}

pub(crate) fn detail(db: &mut Connection, query: DetailQuery) -> Result<Detail> {
    let tx = db.transaction()?;
    study::check_dataset(Some(&query.dataset), &db::dataset(&tx)?)?;
    let target = match (query.mark, query.card, query.version) {
        (Some(mark), None, None) => marked_target(&tx, mark)?.ok_or(Rejected::Stale)?,
        (None, Some(card), Some(version)) => CardKey { card, version },
        _ => return Err(Rejected::Invalid.into()),
    };
    target.validate()?;
    let item = require_version(&tx, &target)?;
    let route = route_for(&tx, &item)?;
    check_disclosure(&tx, &target, "marked", [&route], &|| false)?;
    let saved_notes = read_notes(&tx, &target).ok();
    Ok(Detail {
        item,
        route,
        saved_notes,
    })
}

#[derive(Deserialize)]
pub(crate) struct TacticEditorQuery {
    dataset: String,
    card: String,
    version: String,
}

#[derive(Serialize)]
pub(crate) struct TacticEditor {
    title: String,
    route: chess::Route,
}

pub(crate) fn tactic_editor(db: &mut Connection, query: TacticEditorQuery) -> Result<TacticEditor> {
    let tx = db.transaction()?;
    study::check_dataset(Some(&query.dataset), &db::dataset(&tx)?)?;
    let target = CardKey {
        card: query.card,
        version: query.version,
    };
    let item = require_version(&tx, &target)?;
    ensure!(
        item.kind == "tactic" && item.editable,
        Rejected::Unavailable
    );
    let route = route_for(&tx, &item)?;
    check_disclosure(&tx, &target, "authoring", [&route], &|| false)?;
    Ok(TacticEditor {
        title: item.title,
        route,
    })
}

fn route_for(db: &Connection, item: &Item) -> Result<chess::Route> {
    if item.kind == "tactic"
        && let Some(publication) = full_line_store::card_publication(db, &item.target.card)?
    {
        return Ok(publication.route);
    }
    if item.kind == "tactic" && item.editable {
        return Ok(catalog::authored_tactic(db, &item.target.card)?.route);
    }
    catalog::card_answer_route(db, &item.target.card)
}

#[derive(Deserialize)]
pub(crate) struct FeedbackQuery {
    dataset: String,
    run: Option<i64>,
    revision: Option<i64>,
    attempt: Option<i64>,
}

pub(crate) fn feedback(db: &mut Connection, query: FeedbackQuery) -> Result<Option<Detail>> {
    let tx = db.transaction()?;
    study::check_dataset(Some(&query.dataset), &db::dataset(&tx)?)?;
    let Some(issued) = current(&tx, None, chrono::Utc::now().timestamp())? else {
        return Ok(None);
    };
    let addressed = match issued.address {
        ActivityAddress::Contrast { .. } => false,
        ActivityAddress::Opening { run, revision } => {
            query.run == Some(run) && query.revision == Some(revision)
        }
        ActivityAddress::Tactic { attempt, .. } => query.attempt == Some(attempt),
    };
    if !addressed || !issued.shown {
        return Ok(None);
    }
    let target = address(&issued);
    let notes = read_notes(&tx, &target)?;
    if notes.revision == 0 {
        return Ok(None);
    }
    let Some(item) = metadata(&tx, &target.card)?.filter(|item| item.target == target) else {
        return Ok(None);
    };
    let route = route_for(&tx, &item)?;
    Ok(Some(Detail {
        item,
        route,
        saved_notes: Some(notes),
    }))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TacticEdit {
    pub dataset: String,
    pub request: String,
    pub target: CardKey,
    pub name: String,
    pub pgn: String,
}

pub(crate) struct TacticEditKey {
    pub request: String,
    dataset: String,
    target: CardKey,
    fingerprint: String,
    route_positions: Vec<String>,
}

pub(crate) enum TacticEditChange<Replacement> {
    Rename { name: String, route: chess::Route },
    Replace(Replacement),
}

impl TacticEdit {
    pub(crate) fn prepare(
        self,
        db: &Connection,
        deadline: Option<std::time::Instant>,
        cancelled: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<Result<(TacticEditKey, TacticEditChange<tactic_import::Parsed>), Receipt>> {
        validate_identity(db, &self.dataset, &self.request)?;
        self.target.validate()?;
        tactic_import::ensure_pgn_size(&self.pgn).map_err(tactic_import::Rejection::invalid)?;
        let fingerprint =
            chess::id(&["replace-personal-tactic-v1", &serde_json::to_string(&self)?]);
        if let Some(receipt) = replay(db, &self.request, &fingerprint)? {
            return Ok(Err(receipt));
        }
        let item = require_version(db, &self.target)?;
        ensure!(
            item.kind == "tactic" && item.editable,
            Rejected::Unavailable
        );
        let route = route_for(db, &item)?;
        let mut route_positions = Vec::with_capacity(route.moves.len());
        chess::visit_route(&route, |_, board, _| {
            route_positions.push(chess::position_id(board));
            Ok(())
        })?;
        check_tactic_edit_disclosure(
            db,
            &self.target,
            &route_positions,
            chrono::Utc::now().timestamp(),
        )?;
        let parsed = tactic_import::parse_before(
            tactic_import::Input {
                name: Some(self.name),
                format: Some(tactic_import::Format::GenericPgn),
                first_move_is_setup: Some(false),
                setup_default: None,
                source: tactic_import::OptionsInput {
                    pgn: self.pgn,
                    puzzle_url: None,
                },
            },
            false,
            deadline,
            cancelled,
        )
        .map_err(tactic_import::Rejection::invalid)?;
        let change = match parsed.title_for_unchanged_route(&route) {
            Some(name) => TacticEditChange::Rename {
                name: name.to_owned(),
                route,
            },
            None => TacticEditChange::Replace(parsed),
        };
        Ok(Ok((
            TacticEditKey {
                request: self.request,
                dataset: self.dataset,
                target: self.target,
                fingerprint,
                route_positions,
            },
            change,
        )))
    }
}

pub(crate) fn apply_tactic_edit(
    db: &mut Connection,
    (key, change): (TacticEditKey, TacticEditChange<tactic_import::Prepared>),
) -> Result<Receipt> {
    let tx = db.transaction_with_behavior(Immediate)?;
    validate_identity(&tx, &key.dataset, &key.request)?;
    if let Some(receipt) = replay(&tx, &key.request, &key.fingerprint)? {
        return Ok(receipt);
    }
    let before = tx.total_changes();
    let previous = require_version(&tx, &key.target)?;
    ensure!(
        previous.kind == "tactic" && previous.editable,
        Rejected::Unavailable
    );
    let now = chrono::Utc::now().timestamp();
    let issued = if matches!(&change, TacticEditChange::Replace(_)) {
        current_tactic_to_close(&tx, &key.target)?
    } else {
        None
    };
    check_tactic_edit_disclosure(&tx, &key.target, &key.route_positions, now)?;
    let receipt = match change {
        TacticEditChange::Rename { name, route } => {
            ensure!(route_for(&tx, &previous)? == route, Rejected::Stale);
            catalog::rename_authored_tactic(&tx, &previous.target.card, &name)?;
            Receipt::Renamed { target: key.target }
        }
        TacticEditChange::Replace(prepared) => {
            let puzzle = prepared.publish(&tx)?;
            ensure!(puzzle.id != previous.target.card, Rejected::Invalid);
            // An existing identical personal puzzle keeps its own Learning and publication.
            tactic_capture::bind_solution(&tx, &puzzle)?;
            tactic_capture::retain_source(&tx, &previous.target.card, &puzzle.id)?;
            if let Some(issued) = issued {
                close(&tx, &issued, now)?;
            }
            catalog::retire_authored_tactic(&tx, &previous.target.card)?;
            queue_store::cancel(&tx, &previous.target.card)?;
            let target = metadata(&tx, &puzzle.id)?.ok_or(Rejected::Stale)?.target;
            study_marks::replace(
                &tx,
                (&key.target.card, &key.target.version),
                Some((&target.card, &target.version)),
            )?;
            Receipt::Replaced { target }
        }
    };
    remember(&tx, &key.request, &key.fingerprint, &receipt)?;
    catalog::check_opening_write_budget(&tx, before)?;
    tx.commit()?;
    Ok(receipt)
}

#[cfg(test)]
mod tests;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AnalysisKind {
    Opening,
    Tactic,
    Contrast,
}

#[derive(Deserialize)]
pub(crate) struct AnalysisQuery {
    dataset: String,
    kind: AnalysisKind,
    id: i64,
    revision: Option<i64>,
}

pub(crate) fn analysis(db: &mut Connection, q: AnalysisQuery) -> Result<serde_json::Value> {
    use serde_json::json;
    ensure!(q.id > 0 && q.dataset.len() <= 128, Rejected::Invalid);
    let tx = db.transaction()?;
    db::check_dataset(&tx, &q.dataset)?;
    let decisions = match q.kind {
        AnalysisKind::Opening => vec![opening_line::analysis_decision(
            &tx,
            q.id,
            q.revision.filter(|r| *r >= 0).ok_or(Rejected::Invalid)?,
        )?],
        AnalysisKind::Tactic => vec![study_store::analysis_decision(&tx, q.id)?],
        AnalysisKind::Contrast => {
            crate::contrast::analysis_boards(&tx, q.id, catalog::opening_card_id)?
        }
    };
    let hidden = withheld_opening_positions(&tx)?;
    let mut boards = vec![];
    for decision in decisions {
        if chess::route_crosses_positions(&decision.route, &hidden, &|| Ok(()))? {
            return Ok(json!({"dataset":q.dataset,"withheld":true}));
        }
        let mut editor = None;
        if let Some((card, version)) = decision.target {
            // Authoring is optional. An unavailable catalog cannot invalidate issued practice.
            if let Some(item) = metadata(&tx, &card)
                .ok()
                .flatten()
                .filter(|i| i.target.version == version)
            {
                editor = Some(
                    json!({"kind":item.kind,"editable":item.editable,"title":item.title,"card":card,"version":version}),
                );
            }
        }
        boards.push(
            json!({"route":decision.route,"color":decision.color,"ply":decision.ply,
            "repertoire_id":decision.repertoire,"editor":editor}),
        );
    }
    Ok(json!({"dataset":q.dataset,"boards":boards}))
}
