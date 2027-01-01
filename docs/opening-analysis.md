# Opening analysis

## Priority gaps

Openings → Gaps shows combined White and Black coverage from the standard
starting position through the learner's tenth move. A saved reply from any
active same-color repertoire covers its canonical position. Linked variants
supply their effective published replies, including inherited replies and
explicit overrides. Lead-in moves before the authored start supply history.
Identical replies count once. Distinct saved learner replies split forecast
weight in proportion to Maia's probabilities among those replies. Transposed
paths retain their own Maia history, then contribute to the same ranked gap.

Games supplies one canonical replay per recent archive entry. Coverage sees the
first uncovered learner decision, an intentionally outside edge, reaching move
ten, an early end, a held reply, or a departure from all available saved learner
moves. Games covers the latest 30 local Study days.

Priority Gaps ranks actual opponent-first departures ahead of every other
gap. An opponent move beyond the last saved learner move counts. A setup move
still in the authored line does not qualify for promotion. An uncovered
setup can remain in the fallback list. When it leads to a verified learner
miss within ten moves, only the correction is eligible. Follow matching
setup moves to a later opponent departure. A game ending on that opponent
move counts if the learner has a legal decision to make. Automatic
corrections still follow the saved recovery setting and existing eligibility
rules. A linked reply is a valid alternative during game verification.
When a linked path returns to a shared position, follow its published base
continuations. Setup moves after reentry belong to the linked path until
the base line's authored start. If a changed publication cannot prove
that transposed setup by an exact current prefix, refresh the ranking.
At each replacement, follow the linked moves until the next
verified return to shared play. Coverage stops at a held decision without
an available reply, including one reached after a linked line returns to
shared play. A different move order can bypass it. Game verification
matches played moves on active authored routes even when a parent card is
held. Only an active, unambiguous target can receive a correction. Daily
Study separately checks whether the required parents can be practised. An
inherited learner miss uses the actual game ply and the verified base line
for correction.
A changed base or linked publication invalidates pending verification.
Accepted receipts keep their effects. Coverage never reads or writes correction, Learning or Queue state.

Each game contributes 2^(-age in local days / 7) using its played date.
For a promoted position, divide its summed opponent-first weights plus
Maia's probability by the weighted total of games for that color plus one.
Without Maia use the weighted game share alone. All other gaps keep their
previous order, including the 20-game prior. Counts and the latest encounter
date describe actual games. Missing sources leave affected rows provisional.

The background archive reader captures the same version of the authored
book as Coverage under its existing 32 MiB book budget. It checks the first
departure over at most 20 plies of each eligible game. Linked paths use
the branch capture limits of 128 scopes, 250,000 plies and 100,000 reply
reads, including generated continuations. A failed capture leaves game evidence
unavailable. Import changes the archive revision atomically. Visible Priority
Gaps coalesces refresh requests and the nightly worker prepares in the
background. Publication rechecks all revisions and the local day. Neither
import nor an accepted reply waits on calculation.

The board's **Outside repertoire** action records the learner color, canonical
position, exact legal move and either one base repertoire or linked variant, or
all repertoires for that side. A scoped mark removes that contributor from the
branch. Other repertoires still supply their published replies. A global mark
stops the branch and contributes to the outside total. If no unmarked coverage
remains at a learner decision, Coverage reports the missing reply or the
intentionally outside outcome.

In **Priority gaps**, choose **Review marking … outside repertoire**, select
one repertoire under **Apply to**, and check the name before confirming.
When the opponent replies, Coverage remembers which unmarked repertoires
supplied your immediately preceding move. For an opponent departure, an
exact setup prefix and a matching authored reply can both supply that move.
A setup cannot override a different live learner reply.
If all contributors exclude the opponent reply,
a missing response counts as outside in both the forecast and game replay.
An unmarked published response at the resulting position still counts,
including a transposition. Held responses remain unresolved. At the first
move there is no preceding contributor, so the ordinary side-wide rule applies.

For example, after 1.d4 Nf6 2.Bf4, excluding Bf4 in the only repertoire
playing Nf6 stops that gap. A Slav playing 1...d5 cannot keep it open.
Adding a second repertoire playing Nf6 makes the branch eligible again.
This uses the existing bounded route and published contributor sets (up to
128 scopes), with no extra database reads or writes during fresh traversal.
Older addressed gaps recheck the route against current publications and marks
before display or authoring, including the final opponent move. The combined input
version invalidates old rankings. Retained marks need no migration.

**Restore to coverage** removes the exact mark.
Marks leave authored openings, Study scheduling, and Learning untouched.
Select a repertoire and play a move in Browse to open its mark form, or open
the form from a Priority gap board or a selected repertoire scan gap. The
conditional scan shows its authored and studied forecast. Its mark action
affects the combined coverage and Priority gaps. Each form reads the addressed
Coverage handoff on demand and rechecks it while visible. The form shows same-color saved
replies by repertoire. For an opponent move it checks the position after that
move. For a learner move it checks the current decision. It identifies replies
remaining at that position after the selected mark, accounting for existing
marks on the exact lead-in, the addressed opponent move, and the saved reply.
A transposition uses its own lead-in. For a side-wide mark or a mark with no
verified reply remaining, **Continue to confirmation** opens the warning.
Cancel dismisses the warning without delivering a command.

This evidence describes the current publication in the mark-page snapshot.
Catalog supplies at most one indexed, unheld published base reply per choice.
An inherited base reply, an indexed local variant candidate, or a scope
omitted from the picker can make the check incomplete. Catalog and Variants
supply bounded roster lookaheads that account for retained scopes outside the
picker's address limit. Variants supplies only the addressed candidate fact.
Incomplete and unavailable evidence leaves a mark available with an explicit
confirmation if no reply is verified. A protected learner decision withholds
reply evidence. The mark command and its receipt use the existing exact edge,
dataset, revision and owning disclosure checks. Reply evidence is advisory and
is never an input to the writer or to receipt recovery.

Mark and restore commands check the addressed dataset and exact receipt before
fresh edge, target, and capacity checks. Coverage rejects an invalid edge,
unavailable destination, or addition beyond 4,096 active marks with an addressed
terminal result. Restore stays available at capacity and for a retained mark
whose repertoire disappeared. The browser retains the exact command until it
receives a receipt or an authoritative rejection from the addressed transaction.

The Outside repertoire panel polls its addressed page every 1.8 seconds while
visible and rereads after a mark or restore settles. Opening the panel cancels
the ranked report delivery and clears that report's disclosed rows. The panel
keeps its current offset while replacing each response with the result checked
against current Study disclosure. It clears the page on hide and rechecks that
offset on return. Ranking and model availability leave the panel usable.
Choosing Priority gaps dismisses the handoff and opens the ranked list. An
open gap board rechecks its own address if the ranked list refresh fails.
Accepted marks and replies each recover through their own exact journal.
After a confirmed reply save, Priority gaps immediately offers the next
available ranked position from its authorized list. Its addressed check can
skip a position already resolved by the save. Priority preparation continues
in the background; a newly published order is used at the next navigation
without replacing the active board or draft. If a requested next page has been
replaced, navigation continues from the newly authorized order.

Scan a repertoire uses the same continuation behavior within the chosen base
or linked repertoire, starting line and horizon. Each old candidate must pass
an addressed check of the current repertoire's route and missing reply before
it can be edited or saved. Coverage and probabilities from the earlier scan
remain available while Maia refreshes in the background. Navigation adopts
a refreshed report when the active position's new rank is known. If it is
outside the first refreshed page, Previous and Skip continue through the
retained authorized order until its refreshed rank is known, the user returns
to the list, or an accepted save advances. If the complete refreshed report
confirms the position is absent, Skip starts at its first remaining candidate
and Previous continues through the retained order. Any unsaved draft stays on
its original address. If a base or linked repertoire save is accepted after
more draft work at the same address, the receipt remains accepted and newer
pasted PGN or explored board branches stay available to copy independently.
Automatic advance and its follow-up scan resume after explicit discard of
that retained draft. A recovered receipt without exact draft identity also
preserves any nonempty draft. If a saved comparison editor is open, it remains
an independent addressed editor and reauthorizes its own line while the
closed outer gap board remains hidden. Continuation waits until that editor
closes. Scoped tabs serialize draft writes and navigation. If another tab
advances before a delayed editor write can be accepted, its typed PGN is
available as a same-tab copy under the original disclosure basis.
A stale forecast cannot be applied to opening order. A new reviewed batch
save requires the forecast's authored repertoire revision to remain current.
Forecast input or model supersession alone affects ranking, while unchanged
authored reply revisions may still authorize the continuation. Exact accepted
receipts and admitted batch checkpoints remain recoverable.

Coverage reads the dataset, mark revision and one page of 30 marks with one
lookahead in the same snapshot as Study's withheld positions. An optional
Browse handoff contains one exact edge and is capped at 2 KiB. The read checks
the edge's legal starting-board prefix, horizon and withholding through the
same rules as a fresh mark. An authorized handoff returns Chess's SAN and up
to 128 same-color base or variant choices. Each choice uses the same 128-byte
target-address bound as the mark command. Address order determines membership,
and Catalog and Variants supply bounded display labels. A withheld handoff
hides its move and choices. A matching mark denied by Study's disclosure rule
clears that handoff. A stale revision refreshes the marked page, where a
freshly authorized handoff can remain available. Accepted receipt recovery
continues through the exact journal.

The read checks the handoff's exact target through the fresh mark command's
scope rule. A current target remains a choice when the choice page omits it
or its label is unavailable. A retired target leaves the side-wide scope and
any available alternates selectable. A retained mark with an unavailable
label keeps its exact restore address. The read has its own
physical admission slot, a 750-millisecond deadline, a two-million-step
SQLite limit, and a 2 MiB response limit. Handoffs check at most 128 scopes.
Roster lookaheads visit up to 129 indexed base addresses and one address past
each base's admitted variant count. The mark checks seek up to 20 distinct
canonical lead-in and addressed opponent edges, matching up to 4,096 active
marks total, and seek the exact edge of each published base reply. They do not
read ranked report rows, Games, Maia, or Learning. Mark pages without a
handoff omit the reply lookup.

The application observes Queue's published-day fact, including a complete empty
order, and attempts one optional nightly preparation per local Study day. It
catches up on startup while the current day's order is available. Queue
publication requires no Coverage work. Nightly and explicit refresh share one
admission slot, a 600-second deadline, and the existing isolated Maia worker.
A deferred or failed source leaves Study, health, Games acceptance, and fresh
authoring independent. The optional worker reclaims and stages at most 96 rows
per write and switches the head only when its exact snapshot basis and staging
cursor match. It retains the last usable report when preparation fails.

The report binds dataset, local Study day, base and variant publication,
exclusion revision, accepted archive revision, and forecast policy. The archive
reader seeks an indexed source-date window with the adjacent days needed for
local time conversion and pages 16 addresses at a time. Each page checks the
captured Games archive revision. The Coverage publisher checks the full report
basis before switching the head. Preparation limits the
snapshot to 128 targets per side, 100,000 reply facts across both sides, 4,096
active marks, at most 8,192 archive pages, and 32,768 standard games per side.
The Maia worker evaluates up to 3,000 paths per side with its existing physical
slot and process deadline. The projection stages up to 32,768 gap rows and
32 MiB of encoded evidence. List pages return up to 30 rows. Every contributing
path must be available to disclose a shared gap. The projection retains at most
128 distinct proof positions per row and 131,072 across preparation. Archive
replay charges each retained position as it builds the proof. Model paths add
to those same sets after replay. An exhausted limit discards the affected
row’s proof and releases its retained positions. The row keeps its ranking
evidence and is unavailable during protected Study.

A gap carries the prepared generation and exact canonical position. The user
chooses a same-color destination. The existing Coverage editor starts a base
line at the exact decision when the report spans several repertoires. The
existing variant authoring path routes a shared gap to its owning base and a
local gap to its linked variant. It verifies the current authored witness.
Previews and fresh writes authorize the recorded paths and the affected move.
An accepted save advances to the next ranked position from its exact receipt.
If the report's authoring basis changes, the command rechecks up to ten addressed
learner decisions against the current authored replies and coverage marks.
For a setup decision without a reply, each surviving base can supply one
indexed page of 128 matching prefixes with a lookahead. A possible linked
reply at that decision, including inheritance from a marked base, requires
a fresh witness. Incomplete proof leaves the address unavailable. A linked
contribution uses an exact retained proof while its owning publication
stays current. Each learner decision retains every contributing variant under
the same 32 MiB projection limit. Excluding one contributor on the opponent’s
reply leaves the others eligible for inspection and saving. The addressed
check reads each needed variant basis at most once and never resolves whole
variant lines. The variant index seeks only the addressed decision. New or
ambiguous coverage at that position requires a new report address. Rechecking
an independent gap reads no unrelated variant routes and requires no
model, Games evidence or newly published ranking.
Older exact receipts remain recoverable after the projection is rebuilt. Fresh saves require a combined report address.

The default reply uses the closest saved position across active same-color repertoires if Stockfish rates the move within 30 centipawns of its best. Similarity owns the distance threshold. The current repertoire contributes other positions, and another repertoire can also contribute a reply at the exact position. If no similar reply qualifies, the board suggests the most played Masters move, or Stockfish's best if a complete rated Lichess result puts it in the top three by win percentage. Automatic recommendations use complete depth-20 scores. While Stockfish is
streaming, interim scores update the display and row order. If analysis is
interrupted, the last scores remain visible and the recommendation can use
Masters. A player can choose and confirm any legal reply directly at any depth.

Openings Browse, saved-line replay, game replay and the opening editor use the same board timeline and sources. The user can step through a published route, try moves in memory and return to the original route. Only the owning editor can stage or save a reply. Study supplies the authorized published card address and handles return after a save. Analysis receives an authorized route and never supplies a Study move, assessment or Queue input.

Games keeps analysis of a suggested alternative with its report. That
workspace cannot transfer its hypothetical moves into an ordinary Library
draft. Recorded replay still supports repertoire authoring. Current ordinary
game drafts explicitly carry a null analysisRef. Older game drafts without
this declaration use the same conservative disclosure check as older
unaddressed Browser drafts. Retain the original Save request during checks.

Tempo UI owns board shortcuts. Left and Right seek one ply in the active
viewer's disclosed timeline. Shift with either arrow seeks its beginning or
end. Home and End do the same with board or move-control focus. F flips the
active board. These keys work on focused editable and read-only boards. Piece
placement uses pointer input or a viewer's existing notation field.

The dispatcher reads the key, focus, board visibility, and the current
viewer's optional cursor, range and entry points. Focus in the board or its
move controls identifies that viewer. From the page background exactly one
board must be visible within the viewport and its scroll containers in the
current dialog or page. Focused scroll regions, unrelated controls and text
entry retain their keys.
Modal coverage, promotion and live move settlement hold shortcut dispatch.
Each event calls at most one board action. Reaching an endpoint again has no
effect. Holding F or X cannot toggle repeatedly. The dispatcher
holds only mounted registrations, performs no fetch or persistence, and
releases its registrations on unmount.

A seek changes the existing viewer cursor and triggers the same position
presentation and addressed analysis reads as the move buttons. A flip changes
orientation for the current view. Openings Browse uses the same session
orientation as its Flip board button. An active Study or Drill board supplies
orientation only, and a finished puzzle supplies its issued solution range
only while solution review is open. The first position in that range is the
issued solver root, which can differ from the normal starting position.

## Opposing threats

Press **X** with focus on an analysis or review board or its move navigation.
The **Threat (X)** button also works by touch. Open **Review solution** to use
it on a completed puzzle. Numbered red arrows illustrate Stockfish's best
successive moves for the waiting side, assuming the other side passes each
time. Each move is applied to the hypothetical board before the next search.
The displayed position and its saved drawings are never changed. Arrow width
shows how much granting that particular move improves the threatening side's
evaluation; the list shows the actual-turn and hypothetical-pass evaluations
and their difference from White's perspective. These are ordinary engine
evaluations assuming legal defense afterward, not a forced variation or proof
of mate under real play.

Stop after the threatening side's evaluation reaches an absolute advantage
of 300 centipawns or a mate in its favor; also stop on check, terminal positions,
or after five moves. Check/terminal at the starting position produces no arrow.
If later analysis is unavailable or busy, keep the completed prefix and
identify why it stopped. Each board starts with threats off.

The optional analysis operation owns only the displayed canonical FEN. Its
2,048-byte request limit, one immediate HTTP admission and five-second
whole-operation deadline bound the entire sequence. Late body extraction,
including malformed JSON, returns unavailable without reserving the engine.
An expired reservation cannot preempt another search. A comparison delivered
past the deadline contributes no step. Return only the timely prefix with
an unavailable stop, or unavailable if there is no such prefix.
The threat reserves the
shared optional engine across at most five sequential two-root, depth-10
comparisons. That reservation can cancel automatic Move analysis and covers
any wait for physical cleanup inside the same deadline. It has no dataset,
Study, Queue, Learning, saved content or profile database reads/writes. The companion retains its
existing optional addressed analysis cache reads/writes. No engine
protocol or normal analysis mode changes. Stockfish admission failure does
not gate other commands. The response is bounded to five legal moves and
typed scores. A visible, enabled threat uses only the displayed FEN and
board scope. It starts independently of ordinary Stockfish analysis,
gap review and other optional requests, even if those are pending or fail.
Only server admission decides whether the engine is busy; a busy or
unavailable threat offers an explicit retry. The browser coalesces seeks,
keeps at most one threat delivery outstanding per board and cancels obsolete
deliveries on position or scope changes, toggling off or hiding. Board
orientation, manual drawings and other move arrows are independent of the
threat search.

## Position evidence and comparison

Visible saved editors and Similar positions share a disclosure check.
A Study change or hidden tab retires displayed saved moves, nested lines
and comparison variations. While visible, recheck the dataset and disclosure
basis five seconds after each check. A changed basis requires fresh addressed
reads. Retain unsaved drafts behind their original identity and restore only
authorized content. Do not replay an edit, save or engine comparison.
Stop observation after the last consumer leaves.

Similar moves and the original reply share one slot claimed before JSON
extraction, a 2 KiB request limit and a 2 MiB response limit. The deadline
covers receipt through encoding. Cancellation retains the physical slot
until the reader finishes.

The active board provides its canonical FEN and exact root and move prefix. Stockfish, Maia, repertoire similarity, rated Explorer and Masters have independent visible reads. Results use the applicable FEN, root and prefix, dataset and repertoire. All five sources start enabled for each visible analysis operation. Source controls apply to that operation. Browse restores the route, cursor, repertoire and orientation independently of the source controls. Changing position aborts obsolete delivery and coalesces seeks for 110 ms before fetching. Hidden sources stop polling or requesting. Each source uses its existing server admission and deadline. Engine variations request two distinct legal roots through the same Stockfish companion, with its single physical slot and five-second deadline.

Opening comparison begins with the current repertoire. The comparison selector pages same-color repertoires using the current dataset. The explicit nearby request reads only one selected repertoire's published position snapshot. It uses the existing two-million-step SQL limit, 250 ms deadline, zero admission wait, one physical reader and 16,384-reply cap. It returns up to ten distinct positions ranked by the existing distance threshold and resolves only those positions and the current reply to published card versions. The lookup and its published reply addresses share one read transaction. An alternate repertoire uses a separate addressed lookup for the original published reply. Empty results and unavailable evidence leave the draft available.

Stockfish comparison consumes exactly two versioned published card addresses in one dataset. Application composition obtains the positions still withheld in active Study and filters nearby evidence before ranking. It reads guard facts and both published reply versions before pair analysis and rechecks them before returning. Comparison uses the existing pair slot, nine-second whole-operation deadline and worker budget. Catalog and the Stockfish adapter receive authorized facts without reading Study state. The editor and the saved-line disclosure each call the guarded authoring lookup using the returned address. Similar positions remain separate from each other's saved content.

## Linked variant editing

Variant previews obtain the current Study disclosure facts in the same
snapshot as their addressed Catalog and Coverage facts. They withhold a
protected base or variant reply before comparing a proposed move. Variant
names, replacement lists and previews verify the requested dataset within the
read snapshot before reading Catalog data. The saved replacement list discloses
the route through each permitted alternate only.
An engine comparison rechecks the profile, variant basis and addressed
positions before returning notation or evaluation under one operation
deadline. Include every pre-move position in both engine lines. An overlap
with blind Study withholds the comparison. A peer change or hide retires
the preview, comparison and pending removal confirmation. Revalidate
visible saved replacements and reports without rerunning Stockfish. Fresh saves recheck the prepared protected-position addresses in
the short writer transaction. An exact accepted or discarded command
recovers its receipt before this recheck. Removing an override first
authorizes its saved lead-in and the affected continuation prefixes. The
writer rechecks those exact positions before archiving a fresh removal.

## Edit and return

The read-only Study disclosure contract obtains the active opening or tactic
positions from their issued state in the caller's snapshot. For opening lines
it reads the current day, phase, role and protected positions from the bounded
issued run. For tactics it checks whether the current attempt is answered and
reads its position. A full-line position comes from the issued root or the
exact accepted move receipt for the unfinished step. A required position that
cannot be verified keeps the guarded operation unavailable. The card action
service still owns activity-bound confirmation and its accepted effects.

A staged replacement carries the existing dataset, line ID and revision, ply, legal UCI and immutable request. Preview runs the same read-only bounded planner used for replacement and verifies the current disclosure rule before delivering the affected routes. It shares the optional removal-preview slot, with a two-second deadline, eight-million-step SQL cap, 2 KiB request limit and existing 2 MiB output cap. A protected preview returns `{"kind":"blind"}` and can be retried after the current Study exercise. Save binds the preview to the exact request, published generation and reply revision, then publishes through the existing staged replacement writer and recovers through the exact journaled command and receipt.

Exact admitted and accepted replacements and removals resolve their existing
job or receipt first. Fresh admission checks one addressed canonical line for
replacement or one published reply position for removal before queuing.
Worker preparation obtains the same disclosure facts before comparing replies
or recording the plan. The bounded plan records the legal positions of the
affected routes off the writer in that read snapshot. Both
generation reservation and publication recheck current Study disclosure
against that footprint. A withheld pending command settles through its
existing terminal status. The preview basis does not grant disclosure after
an exercise starts.

A related edit can change the original draft's published revision. Keep the draft visible and disable saving against the stale revision. A replacement entering the job queue requires a preview basis. Previously admitted predecessor commands still resume through their original identities. A predecessor request that never reached admission requires a new preview. If the original visit closes, unsaved exploration is disposable. Accepted or uncertain saves keep their journal and normal recovery.

## Repertoire decisions from the board

Browse can open analysis at an exact matching repertoire position. The Replace
action prompts for a new legal move on the board or in the move table. The
editor resolves the canonical reply and previews all affected routes before
confirmation. After acceptance, the confirmed route can reopen Browse.

Browse, its branch anchor and its conflict lookup use authoritative withheld
positions supplied by application composition in the same read snapshot as
the addressed catalog. Browse matches only the public prefix and omits saved
replies, example routes and cursor data that would reveal a protected move.
Paging examines at most one page plus one candidate and resumes at a public
path boundary. Reusing a cursor checks its route against current disclosure
facts. The branch anchor and conflict lookup return the same withheld result
for any proposal through a protected position. An allowed editing witness ends
at the addressed reply. Browse restores the user's own moves. It clears saved
tapes and page results when the document hides and checks the current profile
and disclosure again on return.

The Library checks its addressed page and cursor in the same dataset snapshot
as the active Study disclosure facts. Safe pages retain the 100-line limit
and the existing cursor. Hiding the document or receiving a withheld page clears
the affected replay and editing witnesses. A Branch Here draft resumes when
its saved prefix is confirmed again. Exact save journals remain available for
receipt recovery.

Analysis of a saved line carries the original dataset, repertoire, side,
line ID, revision and authorized page address into the Library draft. An
addressed edit instead preserves its card, version and returned line identity.
This includes imported variations and comparison edits. Edit from issued
Study analysis retains the issued address as well. Conceal the tape, name
and controls until every source authorizes the original version. A changed
cursor basis cannot certify a later page. Check on restore, peer invalidation
and return, with five-second visible disclosure checks for missed hints.
Changing the draft or its destination cannot replace its authority.
A pending Save is still retryable. A new board draft entered independently
needs no saved-line check.

Foreground Save preparation records the submitted route's legal position
identities, including lead-in moves. The writer resolves an accepted exact
receipt first. A fresh Save checks those identities against current Study
facts within the write transaction before comparing catalog replies. A direct
line edit checks the addressed saved route before comparing the proposal,
then checks both old and proposed route positions in the writer before
publishing a fresh edit. Offline import uses its separately locked entry point.

Checking coverage transfers the profile, repertoire address and locally entered
board route to Gaps. Browse keeps saved-example playback in its guarded view.
Library draft handoffs use locally entered moves. A separate user action
authorizes the scan. The existing through-move input, report freshness and
cancellation rules apply. A current base or linked-variant gap draft stays
intact if it has edits before dispatch or changes during delivery. The linked
variant override editor retains its PGN and selected ply while reauthorizing
its profile and saved evidence. A variant receipt clears only the unchanged
draft that submitted that exact command.

Coverage can withhold a report page while retaining its addressed identity for
receipt recovery. Gaps clears disclosed pages and selected gap evidence when the
document hides. On return it reauthorizes the first page and the exact selected
page before displaying either gap details or export. Typed PGN in a base or
variant draft stays private until the addressed gap is available again.

Gap reviews and authoring previews check the legal positions of disclosed
moves and examples, then recheck outgoing results after optional work.
Coverage replacement checks all affected routes. For a fresh save, the writer
checks the prepared positions against current disclosure before its first effect.
An exact accepted receipt or admitted batch checkpoint resolves first.
Browse and Gaps use the same PGN link export for disclosed routes.

Browse, ranked and scoped Coverage reports, and Library page sets carry an
opaque disclosure basis from their read snapshot. The server changes it when
the protected position set changes. Browse and Library requests for further
pages carry the previous basis.
A changed basis withdraws the previous pages and saved replay. A Library page
without a basis can start a fresh list, and unbound pagination is unavailable
while a Study answer is protected. Scoped Library reads check the addressed
profile before the basis, then check the cursor and at most 100 saved routes
against the same Study disclosure snapshot. Entered moves and accepted command
recovery remain independent.

Outside repertoire replaces one checked page on each read.

### Provider request admission

Maia and rated Explorer each allow one body in reception, with no waiting
queue. A second receive on the same route returns Busy. Size limits remain
16 KiB and 1 KiB respectively. Incomplete bodies return Unavailable at one
second. A malformed body returns its normal rejection only within this
limit. A late rejection returns Unavailable. Receipt time counts toward
the existing eight-second Maia and five-second Explorer budgets.
A receive permit covers extraction only.
The independent physical worker and credential permits remain held by
their owners through completion, including after HTTP disconnection.
No intake failure schedules provider work or changes saved settings.

Explorer status and move requests share one credential slot with saved token
changes. Disposable lookups pass at most 8 KiB of registration facts over an
inherited local socket to a child of the installed executable. Only the
credential adapter receives the bounded private reply (384 bytes maximum).
The child checks the same profile and file identity as the write path.
The supervisor owns the slot through process exit, including disconnection,
timeout, oversize and failure. It kills and reaps a stalled reader at the
250 ms status deadline or the remaining Explorer request deadline. Durable
token changes continue to hold the slot through the physical write, and
shutdown waits for that write before closing the writer.

A disposable credential result expires at delivery even when the reader
finished earlier. Explorer checks the original deadline before sending a
request, while reading and validating the body, and at delivery. An expired
lookup returns unavailable. A rate-limit reply may change shared backoff
only while the deadline is still open after acquiring the backoff lock.

Before publishing the writer connection, Store verifies that the registered
database path still refers to the opened database. The path can name a
temporary replacement even when SQLite subsequently sees the original.
Store obtains device and inode from the writer's own SQLite file mapping
and compares them to the registered path. A mismatch rejects startup.
If the host cannot identify the mapping, Explorer is unavailable and
the core service still starts subject to SQLite's moved-file check.
Explorer receives the path, dataset and verified file identity by value.
It performs no credential directory lookup during startup. Only an
explicit operation may open that directory.

Maia checks the same deadline before replaying the route, on admission and
immediately before launching the worker for analysis or a free Spar turn.
Late validation errors, terminal positions and busy responses all return
Unavailable. If the supervisor first runs after expiry, it returns
Unavailable without launching a process. Once a worker starts, delivery
stops at the deadline and the slot remains occupied through termination
and reaping.
