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
mod tests {
    use super::*;
    use crate::{daily_store, review, study::Next};

    fn intent(db: &Connection, serial: u64, action: Action) -> Result<Command> {
        Ok(Command {
            dataset: db::dataset(db)?,
            request: format!("e087dbcf-3219-4cfa-a729-{serial:012x}"),
            action,
        })
    }

    fn next(db: &mut Connection, now: i64) -> Result<Option<study::Review>> {
        review::next_at(
            db,
            Next {
                after: None,
                dataset: None,
            },
            now,
        )
    }

    fn prepare(db: &mut Connection, now: i64) -> Result<()> {
        while !queue_store::seed_batch(db)? {}
        daily_store::prepare_test_day(db, now)
    }

    fn add_tactic(db: &Connection, card: &str, due: i64) -> Result<()> {
        let fen = chess::fen(&chess::position("")?);
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES(?1,'tactic',?1,'white',?2,?1,'[\"e2e4\"]')",
            (card, fen),
        )?;
        db.execute(
            "INSERT INTO learning VALUES (?1,1,5,?2,?3)",
            (card, due - 60, due),
        )?;
        Ok(())
    }

    fn prepared_due_basis(db: &Connection, day: &str) -> Result<(Option<i64>, Option<i64>, i64, i64)> {
        Ok(db.query_row(
            "SELECT d.due_head,d.due_coverage,c.coverage,s.revision
             FROM daily_day d CROSS JOIN daily_clock c CROSS JOIN study_order_state s WHERE d.day=?1",
            [day], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?)
    }

    #[test]
    fn marking_a_blind_game_puzzle_keeps_its_motif_in_tactics() -> Result<()> {
        use crate::{full_line, game_puzzles, scanner::MateFinding};
        use serde_json::json;
        use std::time::{Duration, Instant};

        let files = tempfile::tempdir()?;
        let mut db = db::Database::init(&files.path().join("marked-game-puzzle.sqlite3"))?;
        let dataset = db::dataset(&db)?;
        let now = chrono::Utc::now().timestamp();
        let day = learning::day_at(now)?;
        let fen = "4k3/8/3K4/2Q5/8/8/8/8 w - - 0 1";
        let board = chess::position(fen)?;
        let proof = chess::mates::prove(&board, Instant::now() + Duration::from_secs(2))?.unwrap();
        assert_eq!(proof.distance, 2);
        let solution = proof.routes[0].clone();
        let tx = db.transaction()?;
        game_puzzles::publish_mate(&tx, "game", Some(day.parse()?), &MateFinding {
            ply: 7, position: chess::position_id(&board), fen: fen.into(),
            played: "d6c6".into(), covered: false, proof,
        })?;
        assert!(game_puzzles::prepare_study(&tx, &daily_store::game_puzzle_start(&day)?, &day)?);
        tx.commit()?;

        prepare(&mut db, now)?;
        let active = next(&mut db, now)?.unwrap();
        let study::Activity::FullLine { puzzle: blind, .. } = active.activity else {
            panic!("Study should issue the game puzzle");
        };
        assert!(blind.result.is_none() && blind.solution.is_none());
        let mark = intent(&db, 1, Action::Mark { activity: current(&db, None, now)?.unwrap().address })?;
        assert!(matches!(apply_at(&mut db, mark, now)?, Receipt::Marked));
        let marked = list(&mut db, PageQuery { dataset: dataset.clone(), before: None })?;
        assert_eq!(marked.len(), 1);
        assert!(marked[0].current);
        assert_eq!(marked[0].title, "Game puzzle", "Blind Marked entries keep a neutral title");

        let browse = |db: &mut Connection| -> Result<serde_json::Value> {
            Ok(serde_json::to_value(game_puzzles::browse(
                db, serde_json::from_value(json!({"dataset":dataset}))?,
            )?)?)
        };
        let page = browse(&mut db)?;
        let entry = &page["rows"][0];
        assert_eq!(entry["puzzle"], blind.puzzle);
        let mut tactics = game_puzzles::start(&mut db, serde_json::from_value(json!({
            "dataset":dataset, "puzzle":entry["puzzle"], "revision":entry["revision"],
            "request":"e087dbcf-3219-4cfa-a729-000000000002", "practice":true,
        }))?)?;
        assert!(tactics.result.is_none() && tactics.solution.is_none());
        for played in solution.into_iter().step_by(2) {
            tactics = review::move_full_line_at(&mut db, full_line::Move {
                dataset: dataset.clone(), play: tactics.play, step: tactics.step, played: Some(played),
            }, review::FullLineSurface::Tactics {
                first_card: crate::lichess_play::first_card,
            }, now)?.view;
        }
        assert!(matches!(tactics.result.unwrap().rating, learning::Rating::Good));
        let finished = browse(&mut db)?;
        assert_eq!(finished["rows"][0]["puzzle"], tactics.puzzle);
        assert_eq!(finished["rows"][0]["motif"], "Mate in 2");
        Ok(())
    }

    enum GameMissBury {
        BeforeRevision,
        AfterRevision,
        CurrentPublication,
    }

    fn bury_game_miss(scenario: GameMissBury) -> Result<()> {
        use crate::{full_line::{Branch, PublishedExercise}, game_puzzles};
        use std::time::{Duration, Instant};

        let files = tempfile::tempdir()?;
        let mut db = db::Database::init(&files.path().join("bury-game-miss.sqlite3"))?;
        let now = chrono::Utc::now().timestamp();
        let day = learning::day_at(now)?;
        let fen = "7k/5Q2/6K1/8/8/8/8/8 w - - 0 1";
        let proof = chess::mates::prove(&chess::position(fen)?, Instant::now() + Duration::from_secs(2))?.unwrap();
        let branch = |index: usize| Branch {
            moves: proof.routes[index].clone(), endings: Vec::new(), checkmate_finish: true,
        };
        let route = chess::Route { fen: fen.into(), moves: proof.routes[0].clone() };
        let legacy = PublishedExercise::from_source("legacy-game", "bury", "v1".into(), route.clone())?
            .with_branches(vec![branch(0)])?;
        let revised = PublishedExercise::from_source("legacy-game", "bury", "v2".into(), route)?
            .with_branches(vec![branch(0), branch(1)])?;
        let first = &legacy.route().moves[0];
        let tx = db.transaction()?;
        let card = catalog::apply_tactic(&tx, &catalog::prepare_tactic(catalog::TacticInput {
            name: "Legacy game tactic", route: legacy.route(), answers: &legacy.route().moves,
            source: Some(("bury", 7, first)),
        })?)?;
        full_line_store::bind_existing_card(&tx, &legacy, &card)?;
        game_puzzles::publish(
            &tx, "bury", 7, Some(day.parse()?), chess::PuzzleTheme::Unclassified,
            "g6h6", fen, vec![branch(0)], false,
        )?;
        let (puzzle, version): (String, String) = tx.query_row(
            "SELECT puzzle,version FROM game_puzzle_collection WHERE (game,ply)=('bury',7)",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(game_puzzles::enroll_issued(&tx, &puzzle, &version)?.as_deref(), Some(card.as_str()));
        let due = now + 7 * 86_400;
        tx.execute("INSERT INTO learning VALUES (?1,2,3,?2,?3)", (&card, now, due))?;
        let tactics_play = 1;
        let obligation = -tactics_play;
        let miss = queue_store::GamePuzzleMiss::for_play(tactics_play)?;
        assert!(queue_store::admit_game_puzzle_miss(&tx, &card, miss, now)?);
        tx.commit()?;
        let learning = db::learning_snapshot(&db, &card)?;

        prepare(&mut db, now)?;
        let active = next(&mut db, now)?.unwrap();
        let issued = current(&db, None, now)?.unwrap();
        assert_eq!(issued.card, card);
        let work = issued.work.unwrap();
        let issued_marker = |db: &Connection| -> Result<Option<(bool, i64)>> {
            Ok(db.query_row("SELECT immediate,obligation FROM queue_issued WHERE work=?1",
                [work], |row| Ok((row.get(0)?, row.get(1)?))).optional()?)
        };
        assert_eq!(issued_marker(&db)?, Some((true, obligation)));
        assert_eq!(db.query_row("SELECT tactic_charged FROM daily_day WHERE day=?1",
            [&day], |row| row.get::<_, i64>(0))?, 0);

        let withdraw = |db: &mut Connection| -> Result<()> {
            let tx = db.transaction()?;
            catalog::revise_game_fork(&tx, &card, &revised, "Revised legacy game tactic")?;
            tx.commit()?;
            Ok(())
        };
        let bury = |db: &mut Connection| {
            let command = intent(db, 1, Action::Bury { activity: issued.address.clone(), day: day.clone() })?;
            apply_at(db, command, now)
        };
        let pending = |db: &Connection| -> Result<Option<(bool, i64, i64)>> {
            Ok(db.query_row(
                "SELECT immediate,available_after,obligation FROM queue_pending WHERE card_id=?1", [&card],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            ).optional()?)
        };
        let priority = crate::queue::GAME_PUZZLE_MISS_PRIORITY;
        let receipt = match scenario {
            GameMissBury::BeforeRevision => {
                let receipt = bury(&mut db)?;
                let requeued = pending(&db)?;
                withdraw(&mut db)?;
                assert_eq!(pending(&db)?, None, "Revision must fence an already buried game miss");
                assert_eq!(requeued, Some((true, priority, obligation)));
                receipt
            }
            GameMissBury::AfterRevision => {
                withdraw(&mut db)?;
                let saved_lease = issued_marker(&db)?;
                assert_eq!(next(&mut db, now)?.unwrap().attempt, active.attempt);
                let receipt = bury(&mut db)?;
                assert_eq!(pending(&db)?, None, "Bury cannot restore a game miss after its binding changed");
                assert_eq!(saved_lease, None);
                receipt
            }
            GameMissBury::CurrentPublication => bury(&mut db)?,
        };
        assert!(matches!(receipt, Receipt::Buried { .. }));
        assert_eq!(issued_marker(&db)?, None);
        assert_eq!(db::learning_snapshot(&db, &card)?, learning);
        let changes = db.total_changes();
        assert_eq!(serde_json::to_value(bury(&mut db)?)?, serde_json::to_value(receipt)?);
        assert_eq!(db.total_changes(), changes);
        let (tomorrow, next_day) = learning::next_study_day(now)?;
        if matches!(scenario, GameMissBury::CurrentPublication) {
            add_tactic(&db, "ordinary", tomorrow - 60)?;
            prepare(&mut db, tomorrow)?;
            assert!(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM daily_due q JOIN daily_day d ON (q.day,q.generation)=(d.day,d.due_head)
                 WHERE d.day=?1 AND q.card_id='ordinary')",
                [&next_day], |row| row.get::<_, bool>(0),
            )?);
            let resumed = next(&mut db, tomorrow)?.unwrap();
            assert_eq!(
                study_store::test_attempt_card(&db, resumed.attempt)?, card,
                "The current game miss returns ahead of ordinary due work",
            );
            assert_eq!(db.query_row("SELECT immediate,obligation FROM queue_issued WHERE card_id=?1",
                [&card], |row| Ok((row.get::<_, bool>(0)?, row.get::<_, i64>(1)?)))?, (true, obligation));
            assert_eq!(db.query_row("SELECT tactic_charged FROM daily_day WHERE day=?1",
                [&next_day], |row| row.get::<_, i64>(0))?, 0);
        } else {
            prepare(&mut db, tomorrow)?;
            assert!(next(&mut db, tomorrow)?.is_none());
        }
        Ok(())
    }

    fn bury_pgn_capture(recapture_on_expiry: bool) -> Result<()> {
        use anyhow::Context;

        let fixture = tempfile::tempdir()?;
        let mut db = db::Database::init(&fixture.path().join("study.sqlite3"))?;
        let today = chrono::Utc::now().timestamp();
        let yesterday = today - 36 * 60 * 60;
        let dataset = db::dataset(&db)?;
        let capture = crate::tactic_capture::Command::<crate::tactic_import::Input> {
            dataset: dataset.clone(),
            request: "00000000-0000-4000-8000-000000000001".to_owned(),
            input: serde_json::from_value(serde_json::json!({"pgn":"1. h4 d5 2. h5 *"}))?,
        };
        let key = capture.key("capture-pgn-v1")?;
        let prepared = crate::tactic_import::fixture(capture.input)?;
        let accepted = key.apply_with(&mut db, &prepared, |tx, card| {
            queue_store::prepend_capture(tx, card, yesterday)
        })?;
        let card = accepted["id"].as_str().unwrap();
        prepare(&mut db, yesterday).context("prepare capture day")?;
        let attempt = next(&mut db, yesterday).context("issue priority Capture")?.unwrap();
        let issued = current(&db, None, yesterday)?.unwrap();
        assert_eq!(issued.card, card);
        let command = intent(&db, 1, Action::Bury {
            activity: issued.address,
            day: learning::day_at(yesterday)?,
        })?;
        assert!(matches!(apply_at(&mut db, command, yesterday)?, Receipt::Buried { .. }));
        daily_store::order::prepare_test(&mut db, yesterday).context("rebuild after bury")?;
        assert!(next(&mut db, yesterday).context("skip held capture")?.is_none());
        assert!(db::prior_review(&db, card)?.is_none());
        assert!(!db.query_row(
            "SELECT EXISTS(SELECT 1 FROM queue_pending WHERE card_id=?1)", [card], |row| row.get::<_, bool>(0),
        )?);

        let (release, _) = learning::next_study_day(yesterday)?;
        add_tactic(&db, "ordinary", release - 60)?;
        if recapture_on_expiry {
            let recapture = crate::tactic_capture::Command::<crate::tactic_import::Input> {
                dataset: dataset.clone(),
                request: "00000000-0000-4000-8000-000000000002".to_owned(),
                input: serde_json::from_value(serde_json::json!({"pgn":"1. h4 d5 2. h5 *"}))?,
            };
            let key = recapture.key("capture-pgn-v1")?;
            let prepared = crate::tactic_import::fixture(recapture.input)?;
            let saved = key.apply_with(&mut db, &prepared, |tx, card| {
                queue_store::prepend_capture(tx, card, release)
            })?;
            assert_eq!(saved["id"], card);
        }
        crate::daily_store::release_tactic_holds(&mut db, &daily_store::day_at(today)?)?;
        prepare(&mut db, today).context("prepare after hold expiry")?;
        let regular = next(&mut db, today).context("issue ordinary review after expiry")?.unwrap();
        assert_ne!(regular.attempt, attempt.attempt);
        let offered = study_store::test_attempt_card(&db, regular.attempt)?;
        if recapture_on_expiry {
            assert_eq!(offered, card);
            return Ok(());
        }
        assert_eq!(offered, "ordinary");
        review::answer(&mut db, study::AnswerIntentV1 {
            attempt: regular.attempt,
            dataset: dataset.clone(),
            action: study::AnswerAction::Play("e2e4".into()),
        })?;
        let captured = review::next_requested(&mut db, (
            Next { after: Some(regular.attempt), dataset: Some(dataset) },
            Some(queue_store::TacticSource::Captured),
        )).context("resume through Captured practice after expiry")?.unwrap();
        assert_eq!(study_store::test_attempt_card(&db, captured.attempt)?, card);
        Ok(())
    }

    #[test]
    fn buried_pgn_capture_returns_as_ordinary_captured_work() -> Result<()> {
        bury_pgn_capture(false)?;
        bury_pgn_capture(true)
    }

    #[test]
    fn pgn_capture_promotes_an_ungraded_backlog_reservation() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let mut db = db::Database::init(&fixture.path().join("study.sqlite3"))?;
        let now = chrono::Utc::now().timestamp();
        let capture = |db: &Connection, serial| -> Result<_> {
            let command = crate::tactic_capture::Command::<crate::tactic_import::Input> {
                dataset: db::dataset(db)?,
                request: format!("00000000-0000-4000-8000-{serial:012}"),
                input: serde_json::from_value(serde_json::json!({"pgn":"1. h4 d5 2. h5 *"}))?,
            };
            let key = command.key("capture-pgn-v1")?;
            Ok((key, crate::tactic_import::fixture(command.input)?))
        };
        let (key, prepared) = capture(&db, 1)?;
        let accepted = key.apply(&mut db, &prepared)?;
        let card = accepted["id"].as_str().unwrap();
        prepare(&mut db, now)?;
        let active = next(&mut db, now)?.unwrap();
        let issued = current(&db, None, now)?.unwrap();
        let edit = intent(&db, 1, Action::Edit { activity: issued.address, confirm: true })?;
        assert!(matches!(apply_at(&mut db, edit, now)?, Receipt::Editor { .. }));
        assert!(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM queue_pending WHERE card_id=?1)", [card], |row| row.get::<_, bool>(0),
        )?);
        add_tactic(&db, "ordinary", now - 60)?;
        let (key, prepared) = capture(&db, 2)?;
        let saved = key.apply_with(&mut db, &prepared, |tx, card| {
            queue_store::prepend_capture(tx, card, now)
        })?;
        assert_eq!(saved["id"], card);
        prepare(&mut db, now)?;
        let issued = next(&mut db, now)?.unwrap();
        assert_ne!(issued.attempt, active.attempt);
        assert_eq!(study_store::test_attempt_card(&db, issued.attempt)?, card);
        Ok(())
    }

    #[test]
    fn buried_game_miss_is_fenced_by_later_legacy_revision() -> Result<()> {
        bury_game_miss(GameMissBury::BeforeRevision)
    }

    #[test]
    fn legacy_revision_prevents_bury_from_restoring_a_game_miss() -> Result<()> {
        bury_game_miss(GameMissBury::AfterRevision)
    }

    #[test]
    fn current_game_miss_returns_above_due_work_after_bury_expires() -> Result<()> {
        bury_game_miss(GameMissBury::CurrentPublication)
    }

    #[test]
    fn bury_replays_across_reopen_and_returns_via_tomorrows_prepared_order() -> Result<()> {
        let files = tempfile::tempdir()?;
        let path = files.path().join("bury.sqlite3");
        let now = chrono::Utc::now().timestamp();
        let db = db::Database::predecessor(&path, 56)?;
        add_tactic(&db, "a", now - 172_800)?;
        add_tactic(&db, "b", now - 86_400)?;
        db.execute(
            "INSERT INTO games(id,white,black,learner_color,game_ir,occurrence,outcome)
            VALUES('saved-game','W','B','white',zeroblob(8),'saved-game','*')",
            [],
        )?;
        db.execute(
            "INSERT INTO position_notes VALUES ('saved-game',0,1,'Game position context')",
            [],
        )?;
        drop(db);
        db::Database::migrate_games(&path)?;
        let mut db = db::Database::init(&path)?;
        let original_note: String = db.query_row(
            "SELECT text FROM position_notes WHERE game='saved-game' AND ply=0",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(original_note, "Game position context");
        prepare(&mut db, now)?;
        let active = next(&mut db, now)?.expect("issue due card");
        let issued = current(&db, None, now)?.unwrap();
        assert_eq!(issued.card, "a");
        let bury = |db: &Connection| {
            intent(
                db,
                1,
                Action::Bury {
                    activity: issued.address.clone(),
                    day: learning::day_at(now)?,
                },
            )
        };
        let (tomorrow, _) = learning::next_study_day(now)?;
        let expired = bury(&db)?;
        let rejected = apply_at(&mut db, expired, tomorrow);
        assert!(matches!(
            rejected.unwrap_err().downcast::<Rejected>()?,
            Rejected::StaleDay
        ));
        let request = bury(&db)?;
        let reply = apply_at(&mut db, request, now)?;
        assert!(matches!(reply, Receipt::Buried { .. }));
        let stale = study::AnswerIntentV1 {
            dataset: db::dataset(&db)?,
            attempt: active.attempt,
            action: study::AnswerAction::Reveal,
        };
        assert!(
            review::answer(&mut db, stale)
                .err()
                .is_some_and(|error| error.is::<Conflict>())
        );
        drop(db);

        let mut db = db::Database::open(&path)?;
        let request = bury(&db)?;
        let replayed = apply_at(&mut db, request, tomorrow)?;
        assert_eq!(
            serde_json::to_string(&reply)?,
            serde_json::to_string(&replayed)?
        );
        assert_eq!(db.total_changes(), 0);
        let late_mark = intent(
            &db,
            2,
            Action::Mark {
                activity: issued.address,
            },
        )?;
        assert!(matches!(
            apply_at(&mut db, late_mark, now)?,
            Receipt::Marked
        ));
        assert_eq!(
            db.query_row("SELECT card FROM study_card_marks", [], |row| row
                .get::<_, String>(0))?,
            "a"
        );
        prepare(&mut db, now)?;
        assert_eq!(queue_store::counts(&db, now)?.unwrap()["reviews"], 1);
        let other = next(&mut db, now)?.expect("other due card");
        assert_eq!(current(&db, None, now)?.unwrap().card, "b");
        let dataset = db::dataset(&db)?;
        review::answer(
            &mut db,
            study::AnswerIntentV1 {
                dataset: dataset.clone(),
                attempt: other.attempt,
                action: study::AnswerAction::Play("e2e4".into()),
            },
        )?;
        prepare(&mut db, now)?;
        assert!(
            review::next_at(
                &mut db,
                Next {
                    after: Some(other.attempt),
                    dataset: Some(dataset.clone())
                },
                now
            )?
            .is_none()
        );
        let (tomorrow, _) = learning::next_study_day(now)?;
        prepare(&mut db, tomorrow)?;
        assert!(
            review::next_at(
                &mut db,
                Next {
                    after: None,
                    dataset: Some(dataset)
                },
                tomorrow
            )?
            .is_some()
        );
        assert_eq!(current(&db, None, tomorrow)?.unwrap().card, "a");
        let original: Option<String> = db.query_row(
            "SELECT result FROM attempts WHERE id=?1",
            [active.attempt],
            |row| row.get(0),
        )?;
        assert!(original.is_none());
        Ok(())
    }

    #[test]
    fn analysis_requires_acceptance_and_preserves_correction() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let files = tempfile::tempdir()?;
        let mut db = db::Database::init(&files.path().join("analysis.sqlite3"))?;
        let now = chrono::Utc::now().timestamp();
        add_tactic(&db, "solver", now - 60)?;
        prepare(&mut db, now)?;
        let issued = next(&mut db, now)?.unwrap();
        let query = || AnalysisQuery {
            dataset: issued.dataset.clone(),
            kind: AnalysisKind::Tactic,
            id: issued.attempt,
            revision: None,
        };
        assert!(analysis(&mut db, query()).is_err());
        let give_up = study::AnswerIntentV1 {
            dataset: issued.dataset.clone(),
            attempt: issued.attempt,
            action: study::AnswerAction::Reveal,
        };
        review::answer(&mut db, give_up)?;
        let writes = db.total_changes();
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read { table_name, .. }
                if table_name.starts_with("queue_")
                    || table_name.starts_with("daily_")
                    || table_name.starts_with("prepared_")
                    || matches!(table_name, "learning" | "deck" | "study_work") =>
            {
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }));
        let result = analysis(&mut db, query())?;
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        assert_eq!(result["boards"][0]["route"]["moves"][0], "e2e4");
        assert_eq!(result["boards"][0]["editor"]["card"], "solver");
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name: "active_cards",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let replay = analysis(&mut db, query())?;
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        assert_eq!(replay["boards"][0]["route"], result["boards"][0]["route"]);
        assert!(replay["boards"][0]["editor"].is_null());
        assert_eq!(db.total_changes(), writes);
        assert!(crate::tactic_correction::pending(
            &db,
            "answer",
            issued.attempt
        )?);
        Ok(())
    }

    #[test]
    fn analysis_uses_the_accepted_solution_for_single_answers() -> Result<()> {
        for (submitted, expected) in [("d2d4", "d2d4"), ("a2a3", "e2e4")] {
            let files = tempfile::tempdir()?;
            let mut db = db::Database::init(&files.path().join("solution.sqlite3"))?;
            let now = chrono::Utc::now().timestamp();
            add_tactic(&db, "solver", now - 60)?;
            db.execute(
                r#"UPDATE cards SET answers='["e2e4","d2d4"]' WHERE id='solver'"#,
                [],
            )?;
            prepare(&mut db, now)?;
            let issued = next(&mut db, now)?.unwrap();
            review::answer(&mut db, study::AnswerIntentV1 {
                dataset: issued.dataset.clone(),
                attempt: issued.attempt,
                action: study::AnswerAction::Play(submitted.into()),
            })?;
            let query = || AnalysisQuery {
                dataset: issued.dataset.clone(),
                kind: AnalysisKind::Tactic,
                id: issued.attempt,
                revision: None,
            };
            let board = analysis(&mut db, query())?;
            assert_eq!(board["boards"][0]["route"]["moves"][0], expected);

            // A retained receipt may include stale feedback alongside the accepted answer.
            let legacy = serde_json::json!({
                "rating": if submitted == expected { "Good" } else { "Again" },
                "answers": ["e2e4", "d2d4"],
                "display_move": "b2b3",
            });
            db.execute(
                "UPDATE attempts SET result=?1,submission=?2 WHERE id=?3",
                rusqlite::params![legacy.to_string(), serde_json::to_string(submitted)?, issued.attempt],
            )?;
            let retained = analysis(&mut db, query())?;
            assert_eq!(retained["boards"][0]["route"], board["boards"][0]["route"]);
        }
        Ok(())
    }

    #[test]
    fn analysis_teach_checks_the_address_before_reading_issued_content() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let files = tempfile::tempdir()?;
        let path = files.path().join("analysis-teach.sqlite3");
        let mut db = db::Database::init(&path)?;
        let now = chrono::Utc::now().timestamp();
        catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Teach analysis".into(),
                color: "white".into(),
                route: chess::Route {
                    fen: String::new(),
                    moves: vec!["e2e4".into()],
                },
                start_at: 0,
            },
            None,
        )?;
        prepare(&mut db, now)?;
        let issued = next(&mut db, now)?.unwrap();
        let view = serde_json::to_value(&issued)?;
        assert_eq!(view["opening"]["role"], "teach");
        let run = view["opening"]["run"].as_i64().unwrap();
        let revision = view["opening"]["revision"].as_i64().unwrap();
        let query = |id, revision| AnalysisQuery {
            dataset: issued.dataset.clone(),
            kind: AnalysisKind::Opening,
            id,
            revision: Some(revision),
        };
        let writes = db.total_changes();
        for allow_payload in [true, false] {
            db.flush_prepared_statement_cache();
            db.authorizer(Some(move |context: AuthContext<'_>| match context.action {
                AuthAction::Read {
                    table_name: "opening_session_run",
                    column_name,
                } if !matches!(column_name, "id" | "state" | "day")
                    && !(allow_payload && column_name == "exercise") =>
                {
                    Authorization::Deny
                }
                _ => Authorization::Allow,
            }));
            if allow_payload {
                let replay = analysis(&mut db, query(run, revision))?;
                assert_eq!(replay["boards"][0]["route"]["moves"][0], "e2e4");
                assert_eq!(replay["boards"][0]["editor"]["kind"], "opening");
            } else {
                for invalid in [query(run + 1, revision), query(run, revision + 1)] {
                    let error = analysis(&mut db, invalid).unwrap_err();
                    assert!(
                        matches!(error.downcast_ref::<Conflict>(), Some(Conflict::Attempt)),
                        "{error:#}"
                    );
                }
            }
            db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        }
        assert_eq!(db.total_changes(), writes);
        Ok(())
    }

    #[test]
    fn analysis_uses_the_issued_opening_after_leave() -> Result<()> {
        let files = tempfile::tempdir()?;
        let mut db = db::Database::init(&files.path().join("analysis.sqlite3"))?;
        let now = chrono::Utc::now().timestamp();
        let route = chess::Route {
            fen: String::new(),
            moves: ["e2e4", "e7e5", "g1f3"].map(String::from).to_vec(),
        };
        let book = catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Analysis".into(),
                color: "white".into(),
                route: route.clone(),
                start_at: 0,
            },
            None,
        )?;
        for (ply, due) in [(0, now + 86400), (2, now - 86400)] {
            let position = chess::position_id(&chess::board_at(&route, ply)?);
            db.execute("INSERT INTO learning SELECT id,3,5,?1,?2 FROM cards WHERE repertoire_id=?3 AND position_id=?4",
                (now-172800,due,&book,position))?;
        }
        prepare(&mut db, now)?;
        let issued = next(&mut db, now)?.unwrap();
        let dataset = issued.dataset.clone();
        let mut view = serde_json::to_value(issued)?;
        let id = view["opening"]["run"].as_i64().unwrap();
        let query = |revision| AnalysisQuery {
            dataset: dataset.clone(),
            kind: AnalysisKind::Opening,
            id,
            revision: Some(revision),
        };
        assert!(analysis(&mut db, query(0)).is_err());
        for action in [
            serde_json::json!({"kind":"play","movement":"e2e4"}),
            serde_json::json!({"kind":"advance"}),
            serde_json::json!({"kind":"play","movement":"g1f3"}),
        ] {
            view = review::opening_command_at(
                &mut db,
                opening_line::Command {
                    dataset: dataset.clone(),
                    run: id,
                    revision: view["opening"]["revision"].as_i64().unwrap(),
                    action,
                },
                now,
            )?["view"]
                .clone();
        }
        let revision = view["opening"]["revision"].as_i64().unwrap();
        review::opening_command_at(
            &mut db,
            opening_line::Command {
                dataset: dataset.clone(),
                run: id,
                revision,
                action: serde_json::json!({"kind":"leave"}),
            },
            now,
        )?;
        let result = analysis(&mut db, query(revision))?;
        let board = &result["boards"][0];
        assert_eq!(board["ply"], 2);
        assert_eq!(board["route"]["moves"], serde_json::json!(route.moves));
        assert_eq!(board["editor"]["kind"], "opening");
        Ok(())
    }

    #[test]
    fn scheduled_opening_mark_ignores_prefix_and_keeps_notes_behind_disclosure() -> Result<()> {
        let files = tempfile::tempdir()?;
        let path = files.path().join("opening-mark.sqlite3");
        let now = chrono::Utc::now().timestamp();
        let mut db = db::Database::init(&path)?;
        let route = chess::Route {
            fen: String::new(),
            moves: ["e2e4", "e7e5", "g1f3"].map(String::from).to_vec(),
        };
        let repertoire = catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Study test".into(),
                color: "white".into(),
                route: route.clone(),
                start_at: 0,
            },
            None,
        )?;
        for (ply, due) in [(0, now + 86_400), (2, now - 86_400)] {
            let position = chess::position_id(&chess::board_at(&route, ply)?);
            db.execute("INSERT INTO learning SELECT id,3,5,?1,?2 FROM cards WHERE repertoire_id=?3 AND position_id=?4",
                (now - 172_800, due, &repertoire, position))?;
        }
        prepare(&mut db, now)?;
        let view = serde_json::to_value(next(&mut db, now)?.unwrap())?;
        assert_eq!(view["opening"]["index"], 0);
        let issued = current(&db, None, now)?.unwrap();
        assert!(!issued.shown);
        for serial in 1..=2 {
            let mark = intent(
                &db,
                serial,
                Action::Mark {
                    activity: issued.address.clone(),
                },
            )?;
            apply_at(&mut db, mark, now)?;
        }
        let (mark, target_card): (i64, String) =
            db.query_row("SELECT id,card FROM study_card_marks", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        assert_eq!(target_card, issued.card);
        assert_eq!(
            db.query_row("SELECT count(*) FROM study_card_marks", [], |row| row
                .get::<_, i64>(0))?,
            1
        );
        let target = address(&issued);
        let annotate = intent(
            &db,
            3,
            Action::Annotate {
                target: target.clone(),
                revision: 0,
                notes: Notes {
                    explanation: "Nf3 attacks e5".into(),
                    annotation: "Develop the knight".into(),
                    shapes: vec![Shape {
                        ply: 0,
                        orig: "g1".into(),
                        dest: Some("f3".into()),
                    }],
                },
            },
        )?;
        apply_at(&mut db, annotate, now)?;
        let same_route = catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Second repertoire".into(),
                color: "white".into(),
                route: route.clone(),
                start_at: 0,
            },
            None,
        )?;
        let same_position = chess::position_id(&chess::board_at(&route, 2)?);
        let equivalent = catalog::current_opening_reply(&db, &same_route, &same_position)?
            .unwrap()
            .id;
        assert_ne!(equivalent, issued.card);
        let equivalent = metadata(&db, &equivalent)?.unwrap().target;
        study_marks::mark(&db, &equivalent.card, &equivalent.version)?;
        let equivalent_mark = db.last_insert_rowid();
        let dataset = db::dataset(&db)?;
        assert!(matches!(
            detail(
                &mut db,
                DetailQuery {
                    dataset: dataset.clone(),
                    mark: Some(equivalent_mark),
                    card: None,
                    version: None
                }
            )
            .err()
            .unwrap()
            .downcast::<Rejected>()?,
            Rejected::Blind(..)
        ));
        let query = || DetailQuery {
            dataset: dataset.clone(),
            mark: Some(mark),
            card: None,
            version: None,
        };
        assert!(matches!(
            detail(&mut db, query())
                .err()
                .unwrap()
                .downcast::<Rejected>()?,
            Rejected::Blind(..)
        ));
        let prefix_position = chess::position_id(&chess::board_at(&route, 0)?);
        let prefix_card = catalog::current_opening_reply(&db, &repertoire, &prefix_position)?
            .unwrap()
            .id;
        let prefix = metadata(&db, &prefix_card)?.unwrap().target;
        study_marks::mark(&db, &prefix.card, &prefix.version)?;
        let prefix_mark = db.last_insert_rowid();
        assert!(matches!(
            detail(
                &mut db,
                DetailQuery {
                    dataset: dataset.clone(),
                    mark: Some(prefix_mark),
                    card: None,
                    version: None
                }
            )
            .err()
            .unwrap()
            .downcast::<Rejected>()?,
            Rejected::Blind(..)
        ));
        let open = crate::opening_edit::Locate {
            dataset: dataset.clone(),
            card: prefix.card.clone(),
            version: Some(prefix.version.clone()),
        };
        assert!(matches!(
            locate_opening(&mut db, open)
                .err()
                .unwrap()
                .downcast::<Rejected>()?,
            Rejected::Blind(..)
        ));
        let versionless = crate::opening_edit::Locate {
            dataset: dataset.clone(),
            card: prefix.card.clone(),
            version: None,
        };
        assert!(matches!(
            locate_opening(&mut db, versionless)
                .err()
                .unwrap()
                .downcast::<Rejected>()?,
            Rejected::Blind(..)
        ));
        let activity = match &issued.address {
            ActivityAddress::Opening { run, revision } => ActivityAddress::Opening {
                run: *run,
                revision: revision + 1,
            },
            _ => unreachable!(),
        };
        let wrong_scope = intent(
            &db,
            9,
            Action::OpenAuthoring {
                target: prefix.clone(),
                activity: issued.address.clone(),
                authorization: authorization(&db, &prefix, &issued.address, "marked")?,
            },
        )?;
        assert!(matches!(
            apply_at(&mut db, wrong_scope, now)
                .unwrap_err()
                .downcast::<Rejected>()?,
            Rejected::Stale
        ));
        let stale_confirmation = intent(
            &db,
            8,
            Action::OpenAuthoring {
                target: prefix.clone(),
                authorization: authorization(&db, &prefix, &activity, "authoring")?,
                activity,
            },
        )?;
        assert!(matches!(
            apply_at(&mut db, stale_confirmation, now)
                .unwrap_err()
                .downcast::<Conflict>()?,
            Conflict::Attempt
        ));
        assert_eq!(current(&db, None, now)?.unwrap().address, issued.address);
        let remove = crate::opening_reply_edit::RemoveQuery {
            dataset: dataset.clone(),
            card: prefix.card,
            version: prefix.version,
        };
        assert!(matches!(
            preview_opening_removal(&mut db, remove, &|| false)
                .err()
                .unwrap()
                .downcast::<Rejected>()?,
            Rejected::Blind(..)
        ));
        let ActivityAddress::Opening { run, revision } = issued.address else {
            unreachable!()
        };
        let feedback_query = FeedbackQuery {
            dataset: dataset.clone(),
            run: Some(run),
            revision: Some(revision),
            attempt: None,
        };
        assert!(feedback(&mut db, feedback_query)?.is_none());
        let edit = intent(
            &db,
            4,
            Action::Edit {
                activity: issued.address.clone(),
                confirm: false,
            },
        )?;
        assert!(matches!(
            apply_at(&mut db, edit, now)
                .unwrap_err()
                .downcast::<Rejected>()?,
            Rejected::Blind(..)
        ));
        let edit = intent(
            &db,
            5,
            Action::Edit {
                activity: issued.address,
                confirm: true,
            },
        )?;
        assert!(matches!(
            apply_at(&mut db, edit, now)?,
            Receipt::Editor { .. }
        ));
        assert!(current(&db, None, now)?.is_none());
        let saved = detail(&mut db, query())?;
        assert_eq!(
            saved.saved_notes.as_ref().unwrap().notes.shapes[0].orig,
            "g1"
        );
        assert_eq!(
            saved.saved_notes.unwrap().notes.explanation,
            "Nf3 attacks e5"
        );
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM attempts WHERE result IS NOT NULL",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            0
        );
        Ok(())
    }
    #[test]
    fn personal_tactic_editor_uses_published_moves_even_if_annotations_are_invalid() -> Result<()> {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::Relaxed},
        };
        let files = tempfile::tempdir()?;
        let mut db = db::Database::init(&files.path().join("personal-edit.sqlite3"))?;
        let original = chess::Route {
            fen: chess::fen(&chess::position("")?),
            moves: vec!["e2e4".into()],
        };
        let tx = db.transaction()?;
        let puzzle = catalog::apply_authored_tactic(
            &tx,
            &catalog::prepare_tactic(catalog::TacticInput {
                name: "Personal capture",
                route: &original,
                answers: &original.moves,
                source: None,
            })?,
            Some("https://lichess.org/training/test"),
        )?;
        let target = metadata(&tx, &puzzle.id)?.unwrap().target;
        tx.execute(
            "INSERT INTO study_card_annotations VALUES (?1,?2,1,'incomplete')",
            (&target.card, &target.version),
        )?;
        tx.commit()?;
        let dataset = db::dataset(&db)?;
        let measure_editor = |db: &mut Connection| -> Result<usize> {
            let steps = Arc::new(AtomicUsize::new(0));
            let counter = steps.clone();
            db.progress_handler(
                1,
                Some(move || {
                    counter.fetch_add(1, Relaxed);
                    false
                }),
            );
            let result = tactic_editor(
                db,
                TacticEditorQuery {
                    dataset: dataset.clone(),
                    card: target.card.clone(),
                    version: target.version.clone(),
                },
            );
            db.progress_handler(0, None::<fn() -> bool>);
            assert_eq!(result?.route, original);
            Ok(steps.load(Relaxed))
        };
        let small = measure_editor(&mut db)?;
        db.execute(
            "WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<4000)
             INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             SELECT printf('opening-%d',i),'opening','Unrelated','white',?1,
                    printf('position-%d',i),json_array('e2e4') FROM seq",
            [&original.fen],
        )?;
        let large = measure_editor(&mut db)?;
        assert!(
            large <= 750 && large <= small + 10,
            "Addressed tactic editor used {small} VM steps with an empty opening Catalog and {large} with 4000 unrelated openings"
        );
        let detail = detail(
            &mut db,
            DetailQuery {
                dataset,
                card: Some(target.card),
                version: Some(target.version),
                mark: None,
            },
        )?;
        assert!(detail.saved_notes.is_none());
        assert!(detail.item.editable);
        Ok(())
    }

    #[test]
    fn prepared_tactic_edit_rechecks_newly_blind_study_before_writing() -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        for replace in [false, true] {
            let files = tempfile::tempdir()?;
            let path = files.path().join("edit-race.sqlite3");
            let mut db = db::Database::init(&path)?;
            let original = chess::Route {
                fen: chess::fen(&chess::position("")?),
                moves: vec!["e2e4".into()],
            };
            let tx = db.transaction()?;
            let puzzle = catalog::apply_authored_tactic(
                &tx,
                &catalog::prepare_tactic(catalog::TacticInput {
                    name: "Personal puzzle",
                    route: &original,
                    answers: &original.moves,
                    source: None,
                })?,
                None,
            )?;
            tactic_capture::bind_solution(&tx, &puzzle)?;
            tx.commit()?;
            let target = metadata(&db, &puzzle.id)?.unwrap().target;
            study_marks::mark(&db, &target.card, &target.version)?;
            prepare(&mut db, now)?;
            let prepare_edit = || -> Result<_> {
                let read = db::Database::read(&path)?;
                let snapshot = read.unchecked_transaction()?;
                let (key, change) = TacticEdit {
                    dataset: db::dataset(&snapshot)?,
                    request: "c84def9e-0012-4141-ad4e-000000000001".into(),
                    target: target.clone(),
                    name: "Edited puzzle".into(),
                    pgn: if replace { "1. d4 *" } else { "1. e4 *" }.into(),
                }
                .prepare(&snapshot, None, None)?
                .expect("unaccepted edit");
                let change = match change {
                    TacticEditChange::Rename { name, route } => {
                        assert!(!replace);
                        TacticEditChange::Rename { name, route }
                    }
                    TacticEditChange::Replace(parsed) => {
                        assert!(replace);
                        TacticEditChange::Replace(parsed.verified_fixture()?)
                    }
                };
                Ok((key, change))
            };
            let prepared = prepare_edit()?;
            next(&mut db, now)?.expect("issue the original while the edit is in flight");
            let issued = study_store::card_controls(&db)?.unwrap();
            assert!(!issued.shown);
            assert_eq!(issued.card, target.card);
            assert!(issued.work.is_some());

            let before = db.total_changes();
            let error = apply_tactic_edit(&mut db, prepared)
                .expect_err("new blind attempt must stay active");
            let Rejected::Blind(activity, Some(authorization)) = error.downcast::<Rejected>()?
            else {
                panic!("expected typed authoring authorization");
            };
            assert_eq!(activity, issued.address);
            assert_eq!(db.total_changes(), before);
            assert_eq!(study_store::card_controls(&db)?.unwrap().address, activity);

            let consent = intent(
                &db,
                24,
                Action::OpenAuthoring {
                    target: target.clone(),
                    activity,
                    authorization,
                },
            )?;
            assert!(matches!(apply_at(&mut db, consent, now)?, Receipt::Review));
            assert!(study_store::card_controls(&db)?.is_none());
            let accepted = apply_tactic_edit(&mut db, prepare_edit()?)?;
            let edited = match accepted {
                Receipt::Renamed { target: edited } if !replace => {
                    assert_eq!(edited, target);
                    edited
                }
                Receipt::Replaced { target: edited } if replace => {
                    assert_ne!(edited.card, target.card);
                    edited
                }
                _ => panic!("unexpected edit receipt"),
            };
            assert_eq!(metadata(&db, &edited.card)?.unwrap().title, "Edited puzzle");
            assert_eq!(
                db.query_row("SELECT count(*) FROM learning", [], |row| row
                    .get::<_, usize>(0))?,
                0
            );
            assert_eq!(
                db.query_row("SELECT card FROM study_card_marks", [], |row| row
                    .get::<_, String>(0))?,
                edited.card
            );
        }
        Ok(())
    }

    #[test]
    fn removing_an_unissued_game_review_withdraws_its_prepared_offer() -> Result<()> {
        let files = tempfile::tempdir()?;
        let mut db = db::Database::init(&files.path().join("remove-prepared.sqlite3"))?;
        let now = chrono::Utc::now().timestamp();
        add_tactic(&db, "scheduled-game", now - 1)?;
        db.execute(
            "UPDATE cards SET source_game_id='past-game',source_ply=0 WHERE id='scheduled-game'",
            [],
        )?;
        crate::catalog::publish_game_puzzle_day(
            &db,
            "scheduled-game",
            Some(daily_store::day_at(now)?.parse()?),
        )?;
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             SELECT 'ordinary','tactic','Ordinary',color,fen,position_id,answers
             FROM cards WHERE id='scheduled-game'",
            [],
        )?;
        let key = metadata(&db, "scheduled-game")?.unwrap().target;
        study_marks::mark(&db, &key.card, &key.version)?;
        prepare(&mut db, now)?;
        assert_eq!(daily_store::counts(&db, now)?.unwrap()["reviews"], 1);
        assert_eq!(daily_store::counts(&db, now)?.unwrap()["new"], 1);
        let before = db::learning_snapshot(&db, &key.card)?;

        let command = intent(
            &db,
            30,
            Action::RemoveTactic {
                target: key.clone(),
            },
        )?;
        assert!(matches!(apply_at(&mut db, command, now)?, Receipt::Removed));
        let counts = daily_store::counts(&db, now)?.unwrap();
        assert_eq!(counts["reviews"], serde_json::json!({"at_least":0}));
        assert_eq!(counts["new"], 1);
        assert!(
            next(&mut db, now)
                .err()
                .is_some_and(|error| error.is::<crate::queue::Preparing>()),
            "the withdrawn review must invalidate the previously published head",
        );
        prepare(&mut db, now)?;
        assert_eq!(daily_store::counts(&db, now)?.unwrap()["reviews"], 0);
        let issued = next(&mut db, now)?.unwrap();
        assert_eq!(
            study_store::test_attempt_card(&db, issued.attempt)?,
            "ordinary"
        );
        assert_eq!(db::learning_snapshot(&db, &key.card)?, before);
        Ok(())
    }

    #[test]
    fn removed_game_puzzles_can_finish_tactics_without_study_effects() -> Result<()> {
        use crate::{full_line, game_puzzles, scanner::MateFinding};
        use serde_json::json;
        use std::time::{Duration, Instant};

        for (removed, solved) in [(true, true), (true, false), (false, false)] {
            let files = tempfile::tempdir()?;
            let mut db = db::Database::init(&files.path().join("removed-game-puzzle.sqlite3"))?;
            let dataset = db::dataset(&db)?;
            let now = chrono::Utc::now().timestamp();
            let day = learning::day_at(now)?;
            let fen = "7k/5Q2/6K1/8/8/8/8/8 w - - 0 1";
            let board = chess::position(fen)?;
            let proof = chess::mates::prove(&board, Instant::now() + Duration::from_secs(2))?.unwrap();
            let solved_move = proof.routes[0][0].clone();
            let tx = db.transaction()?;
            game_puzzles::publish_mate(&tx, "game", Some(day.parse()?), &MateFinding {
                ply: 7, position: chess::position_id(&board), fen: fen.into(),
                played: "g6h6".into(), covered: false, proof,
            })?;
            assert!(game_puzzles::prepare_study(&tx, &daily_store::game_puzzle_start(&day)?, &day)?);
            let version: String = tx.query_row("SELECT version FROM game_puzzle_collection", [], |row| row.get(0))?;
            tx.commit()?;

            let finish = |db: &mut Connection, play, played, surface| {
                review::move_full_line_at(db, full_line::Move {
                    dataset: dataset.clone(), play, step: 0, played,
                }, surface, now)
            };
            prepare(&mut db, now)?;
            let selected = next(&mut db, now)?.unwrap();
            let study::Activity::FullLine { puzzle: study_play, .. } = selected.activity else {
                panic!("Study should issue the game puzzle");
            };
            let issued = current(&db, None, now)?.unwrap();
            if removed {
                let mark = intent(&db, 1, Action::Mark { activity: issued.address })?;
                assert!(matches!(apply_at(&mut db, mark, now)?, Receipt::Marked));
                finish(&mut db, study_play.play, Some(solved_move.clone()), review::FullLineSurface::Study)?;
                let marked = list(&mut db, PageQuery { dataset: dataset.clone(), before: None })?;
                let target = marked_target(&db, marked[0].id)?.unwrap();
                let remove = intent(&db, 2, Action::RemoveTactic { target })?;
                assert!(matches!(apply_at(&mut db, remove, now)?, Receipt::Removed));
            } else {
                let bury = intent(&db, 3, Action::Bury { activity: issued.address, day: day.clone() })?;
                assert!(matches!(apply_at(&mut db, bury, now)?, Receipt::Buried { .. }));
            }
            assert_eq!(queue_store::permanently_held(&db, &issued.card)?, removed);
            let learning = db::learning_snapshot(&db, &issued.card)?;
            let tactics = game_puzzles::start(&mut db, serde_json::from_value(json!({
                "dataset":dataset, "puzzle":study_play.puzzle, "revision":version,
                "request":"e087dbcf-3219-4cfa-a729-000000000004", "practice":true,
            }))?)?;
            let settle = |db: &mut Connection| -> Result<serde_json::Value> {
                Ok(serde_json::to_value(finish(
                    db, tactics.play, solved.then(|| solved_move.clone()),
                    review::FullLineSurface::Tactics { first_card: crate::lichess_play::first_card },
                )?.view)?)
            };
            let receipt = settle(&mut db)?;
            assert_eq!(receipt["result"]["rating"], if solved { "Good" } else { "Again" });
            assert_eq!(
                receipt["result"]["game_study"], if removed { "unavailable" } else { "review_queued" },
                "Permanent removal must block the Study effect of a completed Tactics puzzle",
            );
            let writes = db.total_changes();
            assert_eq!(settle(&mut db)?, receipt);
            assert_eq!(db.total_changes(), writes);
            assert_eq!(db.query_row("SELECT count(*) FROM attempts", [], |row| row.get::<_, i64>(0))?, 1);

            let (grades, pending): (i64, i64) = db.query_row(
                "SELECT (SELECT count(*) FROM game_puzzle_tactics_grade), (SELECT count(*) FROM queue_pending)",
                [], |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if removed {
                assert!(receipt["result"]["due_day"].is_null());
                assert_eq!((grades, pending), (0, 0));
                assert_eq!(db::learning_snapshot(&db, &issued.card)?, learning);
            } else {
                assert!(receipt["result"]["due_day"].is_string());
                assert_eq!((grades, pending), (1, 1));
                assert_ne!(db::learning_snapshot(&db, &issued.card)?, learning);
                assert_eq!(db.query_row(
                    "SELECT immediate,available_after,obligation FROM queue_pending WHERE card_id=?1",
                    [&issued.card], |row| Ok((row.get::<_, bool>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
                )?, (true, crate::queue::GAME_PUZZLE_MISS_PRIORITY, -tactics.play));
            }
            prepare(&mut db, now)?;
            assert!(next(&mut db, now)?.is_none(), "The held puzzle is unavailable in current Study");
        }
        Ok(())
    }

    #[test]
    fn retained_removed_game_puzzle_keeps_ready_daily_due_and_exact_tactics_receipt() -> Result<()> {
        use crate::{full_line::{self, Branch, PublishedExercise}, game_puzzles};
        use serde_json::json;

        let files = tempfile::tempdir()?;
        let path = files.path().join("retained-removed-game-puzzle.sqlite3");
        let mut db = db::Database::predecessor(&path, db::GAME_MATERIAL_VERDICT_SCHEMA)?;
        let now = chrono::Utc::now().timestamp();
        let day = learning::day_at(now)?;
        let oldest = daily_store::game_puzzle_start(&day)?.parse::<chrono::NaiveDate>()?;
        let game_day = oldest;
        let fen = "7k/5Q2/6K1/8/8/8/8/8 w - - 0 1";
        let route = chess::Route { fen: fen.into(), moves: vec!["f7e8".into()] };
        let branch = Branch { moves: route.moves.clone(), endings: Vec::new(), checkmate_finish: true };
        let legacy = PublishedExercise::from_source("legacy-game", "held-game", "1".into(), route.clone())?
            .with_branches(vec![branch.clone()])?;
        let collection = PublishedExercise::from_source("game-puzzle", "held-game", "1".into(), route)?
            .with_branches(vec![branch])?;
        let tx = db.transaction()?;
        let card = catalog::apply_tactic(&tx, &catalog::prepare_tactic(catalog::TacticInput {
            name: "Retained game tactic", route: legacy.route(), answers: &legacy.route().moves,
            source: Some(("held-game", 7, "f7e8")),
        })?)?;
        full_line_store::bind_existing_card(&tx, &legacy, &card)?;
        full_line_store::publish(&tx, &collection)?;
        tx.execute(
            "INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,found,motif,mate)
             VALUES ('held-game',7,?1,?2,?3,0,'Mate in 1',1)",
            (collection.key(), collection.version(), game_day.to_string()),
        )?;
        tx.execute("INSERT INTO learning VALUES (?1,2,3,?2,?3)", (&card, now - 600, now - 300))?;
        catalog::publish_game_puzzle_day(&tx, &card, game_day.pred_opt())?;
        tx.commit()?;
        add_tactic(&db, "ordinary", now - 200)?;
        // The ordinary control must stay due after retention migration, so
        // its retained Learning state must imply the date instead of using
        // the helper's sixty-second artificial interval.
        let last = now - 2 * 86_400;
        let due = learning::due_at(1.0, last, crate::learning_store::retention(&db)?)?;
        assert!(due < now);
        db.execute("UPDATE learning SET last_at=?1,due_at=?2 WHERE card_id='ordinary'", (last,due))?;

        let target = metadata(&db, &card)?.unwrap().target;
        study_marks::mark(&db, &target.card, &target.version)?;
        let dataset = db::dataset(&db)?;
        let marked = list(&mut db, PageQuery { dataset: dataset.clone(), before: None })?;
        let target = marked_target(&db, marked[0].id)?.unwrap();
        let remove = intent(&db, 1, Action::RemoveTactic { target })?;
        assert!(matches!(apply_at(&mut db, remove, now)?, Receipt::Removed));
        drop(db);
        db::Database::migrate_games(&path)?;
        let mut db = db::Database::init(&path)?;
        assert!(queue_store::permanently_held(&db, &card)?);
        prepare(&mut db, now)?;
        assert_eq!(daily_store::order::head(&db, &day)?.unwrap().card, "ordinary");
        assert!(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM daily_due q JOIN daily_day d ON (d.day,d.due_head)=(q.day,q.generation)
             WHERE d.day=?1 AND q.card_id='ordinary')",
            [&day], |row| row.get::<_, bool>(0),
        )?);
        let read_projection = |db: &Connection| -> Result<String> {
            Ok(db.query_row(
                "SELECT json_array(
                    (SELECT count(*) FROM game_puzzle_study), p.game_recency_exempt,
                    g.played_day,p.game_played_day,d.due_head,d.due_coverage,c.coverage,s.head,s.revision,
                    (SELECT count(*) FROM game_puzzle_tactics_grade),
                    (SELECT count(*) FROM queue_pending),(SELECT count(*) FROM queue_issued),
                    (SELECT count(*) FROM attempts))
                 FROM prepared_queue p JOIN game_puzzle_day g ON g.card=p.card_id
                 CROSS JOIN daily_day d CROSS JOIN daily_clock c CROSS JOIN study_order_state s
                 WHERE p.card_id=?1 AND d.day=?2",
                (&card, &day), |row| row.get(0),
            )?)
        };
        assert_eq!(db.query_row("SELECT count(*) FROM game_puzzle_study", [], |row| row.get::<_, i64>(0))?, 0);
        let projection = read_projection(&db)?;
        let learning = db::learning_snapshot(&db, &card)?;

        let tactics = game_puzzles::start(&mut db, serde_json::from_value(json!({
            "dataset":dataset, "puzzle":collection.key(), "revision":collection.version(),
            "request":"e087dbcf-3219-4cfa-a729-000000000005", "practice":true,
        }))?)?;
        let settle = |db: &mut Connection| -> Result<serde_json::Value> {
            Ok(serde_json::to_value(review::move_full_line_at(db, full_line::Move {
                dataset: dataset.clone(), play: tactics.play, step: 0, played: Some("f7e8".into()),
            }, review::FullLineSurface::Tactics { first_card: crate::lichess_play::first_card }, now)?.view)?)
        };
        let receipt = settle(&mut db)?;
        assert_eq!(receipt["result"]["rating"], "Good");
        assert_eq!(receipt["result"]["game_study"], "unavailable");
        assert!(receipt["solution"].is_object());
        assert_eq!(read_projection(&db)?, projection, "Unavailable Tactics settlement must preserve ready Daily Due");
        assert_eq!(db::learning_snapshot(&db, &card)?, learning);
        let writes = db.total_changes();
        assert_eq!(settle(&mut db)?, receipt);
        assert_eq!(db.total_changes(), writes);

        let ready_due = prepared_due_basis(&db, &day)?;
        let tx = db.transaction()?;
        assert!(game_puzzles::prepare_study(&tx, &oldest.to_string(), &day)?);
        tx.commit()?;
        assert!(db.query_row("SELECT game_recency_exempt FROM prepared_queue WHERE card_id=?1",
            [&card], |row| row.get::<_, bool>(0))?);
        assert_eq!(prepared_due_basis(&db, &day)?, ready_due,
            "Catalog intake for a permanently held card must keep ready Due");
        let corrected = game_day.succ_opt().unwrap();
        catalog::publish_game_puzzle_day(&db, &card, Some(corrected))?;
        assert_eq!(db.query_row("SELECT game_played_day FROM prepared_queue WHERE card_id=?1",
            [&card], |row| row.get::<_, String>(0))?, corrected.to_string());
        assert_eq!(prepared_due_basis(&db, &day)?, ready_due,
            "Date publication for a permanently held card must keep ready Due");
        let selected = next(&mut db, now)?.unwrap();
        assert_eq!(study_store::test_attempt_card(&db, selected.attempt)?, "ordinary");
        Ok(())
    }

    #[test]
    fn game_puzzle_date_correction_fences_due_on_the_bury_expiry_day() -> Result<()> {
        let files = tempfile::tempdir()?;
        let mut db = db::Database::init(&files.path().join("bury-game-date.sqlite3"))?;
        let now = chrono::Utc::now().timestamp();
        let day = learning::day_at(now)?;
        let played_day = day.parse::<chrono::NaiveDate>()?;
        add_tactic(&db, "game", now - 300)?;
        add_tactic(&db, "ordinary", now - 200)?;
        db.execute("UPDATE cards SET source_game_id='past-game',source_ply=0 WHERE id='game'", [])?;
        catalog::publish_game_puzzle_day(&db, "game", Some(played_day))?;
        prepare(&mut db, now)?;
        let selected = next(&mut db, now)?.unwrap();
        assert_eq!(study_store::test_attempt_card(&db, selected.attempt)?, "game");
        let issued = current(&db, None, now)?.unwrap();
        let bury = intent(&db, 1, Action::Bury { activity: issued.address, day: day.clone() })?;
        assert!(matches!(apply_at(&mut db, bury, now)?, Receipt::Buried { .. }));

        prepare(&mut db, now)?;
        let ready_due = prepared_due_basis(&db, &day)?;
        assert!(ready_due.0.is_some());
        catalog::publish_game_puzzle_day(&db, "game", played_day.pred_opt())?;
        assert_eq!(prepared_due_basis(&db, &day)?, ready_due,
            "Date publication while buried must keep ready Due");

        let (tomorrow, next_day) = learning::next_study_day(now)?;
        prepare(&mut db, tomorrow)?;
        let ready_due = prepared_due_basis(&db, &next_day)?;
        assert!(ready_due.0.is_some());
        assert_eq!(db.query_row("SELECT tactic_hold_until FROM prepared_queue WHERE card_id='game'",
            [], |row| row.get::<_, String>(0))?, next_day);
        catalog::publish_game_puzzle_day(&db, "game", Some(played_day))?;
        let changed = prepared_due_basis(&db, &next_day)?;
        assert_eq!(changed.0, None);
        assert_eq!(changed.1, None);
        assert!(changed.2 > ready_due.2);
        assert!(changed.3 > ready_due.3);
        Ok(())
    }

    #[test]
    fn removing_a_game_tactic_requires_consent_for_the_new_blind_attempt() -> Result<()> {
        let files = tempfile::tempdir()?;
        let mut db = db::Database::init(&files.path().join("remove-race.sqlite3"))?;
        let now = chrono::Utc::now().timestamp();
        add_tactic(&db, "game-tactic", now - 1)?;
        let item = metadata(&db, "game-tactic")?.unwrap();
        assert!(!item.editable);
        let target = item.target;
        study_marks::mark(&db, &target.card, &target.version)?;
        let remove = |db: &Connection| {
            intent(
                db,
                30,
                Action::RemoveTactic {
                    target: target.clone(),
                },
            )
        };
        let pending = remove(&db)?;
        prepare(&mut db, now)?;
        next(&mut db, now)?.expect("issue the marked tactic before its removal arrives");
        let issued = study_store::card_controls(&db)?.unwrap();
        assert!(!issued.shown);
        assert_eq!(issued.card, target.card);
        let before = db.total_changes();
        let error = apply_at(&mut db, pending, now).expect_err("removal cannot close blind Study");
        let Rejected::Blind(activity, Some(authorization)) = error.downcast::<Rejected>()? else {
            panic!("expected typed authoring authorization");
        };
        assert_eq!(activity, issued.address);
        assert_eq!(db.total_changes(), before);
        assert_eq!(study_store::card_controls(&db)?.unwrap().address, activity);
        let consent = intent(
            &db,
            31,
            Action::OpenAuthoring {
                target: target.clone(),
                activity,
                authorization,
            },
        )?;
        assert!(matches!(apply_at(&mut db, consent, now)?, Receipt::Review));
        let retry = remove(&db)?;
        assert!(matches!(apply_at(&mut db, retry, now)?, Receipt::Removed));
        assert!(study_store::card_controls(&db)?.is_none());
        assert!(db.query_row(
            "SELECT until_day IS NULL FROM study_card_holds WHERE card='game-tactic'",
            [],
            |row| row.get::<_, bool>(0)
        )?);
        assert_eq!(
            db.query_row("SELECT count(*) FROM study_card_marks", [], |row| row
                .get::<_, usize>(0))?,
            0
        );
        Ok(())
    }

    #[test]
    fn study_summary_caps_inspection_of_held_pending_cards() -> Result<()> {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::Relaxed},
        };
        let files = tempfile::tempdir()?;
        let mut db = db::Database::init(&files.path().join("summary.sqlite3"))?;
        let now = chrono::Utc::now().timestamp();
        let (_, tomorrow) = learning::next_study_day(now)?;
        prepare(&mut db, now)?;
        fn add(db: &mut Connection, start: i64, end: i64, until: &str) -> Result<()> {
            let tx = db.transaction()?;
            tx.execute(
                "WITH RECURSIVE seq(i) AS (SELECT ?1 UNION ALL SELECT i+1 FROM seq WHERE i<?2)
                 INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                 SELECT printf('held%08d',i),'tactic','Held','white',?3,printf('pos%08d',i),json_array('e2e4') FROM seq",
                (start, end, chess::fen(&chess::position("")?)),
            )?;
            let key = |n| format!("held{n:08}");
            tx.execute(
                "INSERT INTO study_card_holds SELECT id,?3 FROM cards WHERE id BETWEEN ?1 AND ?2",
                (key(start), key(end), until),
            )?;
            tx.execute(
                "INSERT INTO queue_pending(card_id,kind,availability,available_after,accepted_at,obligation) SELECT card_id,kind,availability_version,0,0,NULL
                 FROM prepared_queue WHERE card_id BETWEEN ?1 AND ?2",
                (key(start), key(end)),
            )?;
            tx.commit()?;
            Ok(())
        }
        let measure = |db: &Connection| -> Result<usize> {
            let steps = Arc::new(AtomicUsize::new(0));
            let counter = steps.clone();
            db.progress_handler(
                1000,
                Some(move || {
                    counter.fetch_add(1, Relaxed);
                    false
                }),
            );
            let result = queue_store::counts(db, now)?.unwrap();
            db.progress_handler(0, None::<fn() -> bool>);
            assert_eq!(result["new"], serde_json::json!({"at_least":0}));
            assert_eq!(result["reviews"], serde_json::json!({"at_least":0}));
            assert_eq!(result["captured"], serde_json::json!({"at_least":0}));
            assert_eq!(result["games"], serde_json::json!({"at_least":0}));
            assert_eq!(result["preparing"], true);
            Ok(steps.load(Relaxed))
        };
        add(&mut db, 1, 10020, &tomorrow)?;
        let small = measure(&db)?;
        add(&mut db, 10021, 20020, &tomorrow)?;
        let large = measure(&db)?;
        assert!(
            large <= small + 5,
            "summary steps grew from {small}k to {large}k"
        );
        Ok(())
    }
}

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
