# Study exercise contract

Study renders a published exercise selected by Queue. The exercise controller
cannot inspect the selection reason, retry placement, remaining daily claims,
provider history or engine output. Queue order can change which target arrives;
it cannot change how that target is practised.

## Grading by issued purpose

All blind practice uses the shared purpose decision. A successful practice
answer can advance its own exercise and save its receipt. It cannot enroll,
grade, advance a completion counter, update recall coverage, consume an
allowance, move a review or discharge pending work. A first wrong answer or
reveal records Again and routes the issued target to Study. A comparison is
one joint decision and affects only its pair. Learning includes scheduled
Study and first pack attempts. Guided walkthroughs, correction moves,
free analysis and demonstrations have no grade.

Opening Drill binds the decision to session, incarnation, revision and
action. The read worker may prepare a miss but only the foreground writer
can commit it. Recheck disclosure, introduction, route and reply lifetimes.
Record one external assessment, Learning transition, normal route retry,
next-day review and receipt atomically within the original 250 ms admission
and 128 writes. A different outstanding ply retains its route pause while
the new target gets a spaced card repeat and next-day review. A failed
transaction cannot advance the cursor. Retry the tab's exact pending move
or reveal. After session expiry the same accepted command returns
drill_miss_accepted without disclosing an answer or grading again.

## Supported exercises

Every opening target uses the contextual opening controller. It starts at the
first learner decision on its published route and stops after the selected
target. Introduced prefix decisions are recalled on their first encounter that
day. Exact position/version/move context already covered that day replays;
unintroduced prefix moves are shown without assessment or recall coverage.
A qualifying repertoire mix-up gets one ungraded retry. Other incorrect blind
recall receives Again. Correct incidental recall does not advance its schedule.
The backend supplies the authoritative assessment.

Ordinary single-answer Study accepts tactics only. Published full-line tactics
use the same puzzle controller as Tactics pack play. An opening-shaped ordinary
card is an invalid reply: it cannot open a position-only exercise, autoplay a
lead-in, or enter a guided introduction fallback.

Study uses shared answer presentation helpers for single answers, contextual
openings and tactical solutions. Contextual openings use the board for move
cues and the Study actions menu for commands.

## Moving on after an exercise

On desktop and phone, show a confirmed correct result for **1.5 uninterrupted
visible seconds**, then advance once. The check mark and fade run inside
this interval. Start on the settled final board, after any staged reply.
Intermediate moves keep their own playback timing. Titles, notes fetched in
the background, annotations and explanations have no say in advancement.

Use the shared success timer for every exercise with a successor. Supply
the current dataset and attempt, play and step, run and revision, comparison
mode and revision, or Drill session, incarnation and revision. Cancel on
navigation or replacement. Hiding the tab, covering the exercise, opening its
actions, reviewing the solution or editing a note suspends advancement.
Start a full interval on return. Pending commands and failures keep their
own recovery. Never resend an accepted answer to obtain a successor.

- Study and opening lines use Next, following the Leave receipt for lines.
  Correct two-board comparisons keep both verdicts visible before Finish.
  Daily then requests Next. On-demand practice returns to the comparison.
- Packs use their ordered membership. Game puzzles and motif drills follow
  the current collection and cursor. A focused practice set records its
  current result once and ends at the summary. Never guess a successor
  from an unrelated list, silently change scope or repeat a standalone line.
- Drill restarts after a clean line in a sequence. The session supplies
  `had_miss_or_reveal` for the whole line, including on resume. Only an
  explicit false allows an automatic restart. A new line clears the flag.
- A miss or Reveal requires the issued correction. Keep the original result
  and wait for an explicit Next, Continue or Finish after correction.
  Continuous random game practice alone advances automatically after a
  completed correction and the normal visible success pause. A blind
  retry still in progress has no final result. An accepted alternative
  requiring a guided return to the route retains its original verdict.

## Visible behavior

- Learning boards display a green check or red X for 500 ms, then fade for
  200 ms. Successful automatic continuation waits for settled playback and
  feedback. A miss or Reveal restores the issued decision and displays the
  prescribed move with an arrow. The learner must input the move on the board.
  Opening correction records Again once and returns to blind recall after the
  saved 3–15 distinct other completed cards. A repertoire mix-up preserves the
  one blind retry and names the currently tested repertoire.
- A tactical miss accepts its original assessment immediately and creates one
  ungraded correction on the issued attempt or full-line play in the same
  transaction. The separate correction cursor starts at the missed position
  and advances through the issued solution branch with one learner move and at
  most one opponent reply per command. The original assessment and move
  receipts remain immutable. The addressed correction receipt makes repeat
  delivery effect-free. Next and active-card closure wait for correction;
  the correction itself writes only its cursor and receipt. Neither Learning,
  Queue, analysis sources, nor catalog selection participates in correction.
  Current restores the unfinished cursor. The schema-109 migration restores
  an active missed Study attempt and leaves historical results intact.
- Drill retains correction inside its bounded disposable session. A miss
  reveals the offered move immediately. Restart and filter cannot bypass a
  pending correction; explicitly stopping ends the session. Navigation and
  reload restore its session address while it remains available.
- Spar records named-line departure in the accepted game and shows actual and
  expected notation during review, independent of optional analysis.
- A published missed-capture lesson can accept more than one move for the
  same material win. Feedback lists all issued answers and demonstrates one.
  Any optional engine preference is displayed separately from the assessment.
- `ExerciseFeedback` owns result status and answer notation; `moveShapes` owns
  the answer arrow and destination ring. `answerPresentation` demonstrates an
  issued answer without submitting another move.
- Gameplay and replay boards show a red origin-to-destination arrow for the
  last displayed opponent move, when a concrete move is available. The shared
  board composes this cue with existing answer, analysis and saved annotations.
  It follows the displayed position and the exercise or game's learner color,
  independently of board orientation. A position-only view without an actual
  previous move has no opponent arrow. The cue changes with each displayed
  move, uses no separate timer, and does not affect commands. Opening Study
  retains the initial arrival move with newly issued content and projects the
  previous issued opponent move at deeper prompts, corrections or invalidated positions. A predecessor
  run without initial arrival metadata may omit the first arrow. Neutral
  browsing without a selected repertoire has no learner-side opponent cue.
- Opening Study keeps the board, Study heading and counts, and repertoire name.
  The **Study actions** menu hosts Reveal, card and focus commands, saved card
  notes and any recovery actions. An open menu holds automatic
  exercise progression while receipt recovery continues. A new revision of the
  same opening run updates the available actions and keeps the menu open. A new
  exercise or dataset dismisses the menu. The trigger sits at the lower right
  on desktop and the lower left on narrow screens. Space activates the available Next action.
- When Study reports that an issued line can no longer continue, use
  the existing Leave receipt and Next handoff. Resumed exercises follow
  the same completion rules as fresh ones.
- Correct ordinary Study cards show **Good** when accepted. Ungraded
  opening context and automatic replay carry no assessment.
  An accepted alternate prefix reply may require a guided return to the
  authored route.

## Explain a missed tactic

Study and Tactics keep the green correction arrow and accept the same board
moves whether a lesson appears or not. The first accepted miss or Reveal
starts one optional read when the correction becomes visible. A resumed miss
uses the same address. This applies to single answers and full lines, including
packs, captures and games. Success, blind prompts, openings, comparisons,
Drill and rejected submissions have no explanation request.

### Contracts and direction of dependencies

| Consumer | Owned interface | Permitted facts and effects |
| --- | --- | --- |
| Study and PuzzleBoard | `useTacticExplanation(address, visible, displayedPly, displayedFen)` | Supply a disclosed decision and current display coordinates. Receive an optional panel, shapes and locked preview. No result participates in command construction, admission, playback, continuation or recovery. |
| Explanation controller | `GET /api/tactics/explanations/{kind}/{activity}?dataset=…&miss_ply=…` | Send the dataset, surface, positive immutable attempt or play ID and absolute failed ply. Never send a position, grade, title, attempted move or proposed solution. |
| Optional query | Study Store, full-line Store and correction Store | In one read transaction, validate the dataset, read one accepted decision and its immutable correction snapshot. A single answer must be an active review without a play and match its first demonstrated answer. A Study play must belong to the active attempt. A Tactics play must belong to first play or practice. Require Again and the action at the failed ply. |
| Projection | `chess::evidence::verify(route, attempted, limit)` and `explain(route, attempted, limit, lines)` | Both receive the missed FEN, issued branch suffix, optional original UCI trial and work budget. Only `explain` also receives up to two untrusted principal variations of at most 15 plies each, keyed by the exact FEN after the correction move. Chess validates the moves and returns patterns, replay frames and conditional examples of at most 12 plies. The exchange stopping rule is a heuristic. No callbacks, scores, analysis services or I/O. |
| Projection | `tactic_lesson::compose(evidence)` | A pure mapping from verified values to one lesson and recognition principle. Only the renderer selects wording, SAN, board colors and layout. |
| Board renderer | `decodeLesson(reply, key)` and `presentLessonFrame(lesson, ply, fen, details)` | Require version 1, exact address, demonstrated moves, legal replay and matching frame FEN. Compose lesson shapes with the green guide, opponent move and user marks. Local hide and detail controls apply only to this decision. |

The three address kinds are `study-answer`, `study-play` and `tactics-play`.
The immutable correction stored at acceptance fixes the content version and
selected branch for this address. No new version lookup, schema change or
historical write is needed. A later miss starts at its own position. The
correction cursor is relative to that position. Solution review subtracts
the missed ply from its absolute cursor. Earlier, out-of-range, moving and
unmatched frames draw no clues. Review never switches to a defense chosen by
a detector. Replaying or seeking cannot create a submission.

A successful no-store response contains `version, dataset, kind, activity,
miss_ply, lesson`. The lesson carries `pattern, recognition, moves, frames,
contrast`. Each frame includes relative ply, FEN and material change from the
learner's perspective. A legal mate frame can include the defending king's
net. Undisclosed, superseded, wrong-surface or unsupported decisions return
JSON null. A retained Practice lesson that overlaps an active blind Study position returns 409 opening_answer_withheld. Invalid addresses are rejected, a dataset mismatch returns 409,
and a busy, expired or unreadable projection returns 503. A missing endpoint,
malformed evidence or a stale delivery leaves normal feedback usable.
The controller has one visible request in flight, uses the shared one-second
read timeout and one transient retry after 300 ms, and cancels obsolete reads.
Study uses a single delivery for local playback. A visible Practice lesson
rechecks its own address five seconds after each completed read and on Study
or visibility changes. Clear obsolete clues immediately on invalidation,
denial or hiding. Stop timers and listeners on exit. An authorized board
can remain playable while the lesson is withheld. No browser preference or command journal stores the hint level.

### Proof and presentation rules

Check the demonstrated move for mate in one, then exact mate in two. Enumerate
every legal defense, distinguish king moves from other replies and show
occupied squares separately from covered exits. A legal king move may capture
a piece. For example, after Qd5 the king on d8 may have only c8 and e8 while
the king on d6 covers c7, d7 and e7. Only a proven defense to the learner's
actual trial justifies saying there is no mate on the next move.

For material ideas prefer a proved skewer, pin, discovered check or discovered
attack, then a proved fork, clean hanging piece or positive on-square exchange.
Use the exact geometry that passed the detector's payoff checks. Identify
the slider, front and rear pieces, a pinned recapturer, the vacated square,
both fork targets or the actual exchange sequence as appropriate. Describe
the material result of the exchange only. A positive settled exchange may
end at the first capture. For en passant mark the captured pawn before the
move and the landing square afterwards. A discovered check can identify
material targets only when the payoff proof establishes them. A trial may also demonstrate
stalemate, immediate mate against the learner, a recapture that the solution
prevents or a smaller settled exchange on the same square. A pin can prevent
one piece from recapturing even when another piece can legally take back. Withhold a comparison for Reveal, an
unverified trial or an equally successful mating alternative. Do not infer
intent or loss from a different move alone.

Gold indicates teaching lines. Blue shows targets and the attacks on them.
Red marks king escapes and opponent play. From the green correction's
destination, preview both fork attacks or a pin or skewer's front target.
Draw the same arrows on the resulting board. An attack from a stationary
piece stays hidden behind its blocker until the line actually opens.

For a disclosed checking root that is not mate, Chess enumerates all legal
replies. If no more specific pattern applies, the lesson is Check. The first
resulting frame may include `replies` with each legal `reply` in UCI. A fork,
skewer or discovered check may include one `capture` per reply when the
existing connected payoff proof settles at that capture. If it checks again,
`forced` is the unique legal response, if any. An `extra_target` names a rook
or queen the same piece can legally take after every defense to that second
check. This describes availability only. It makes no claim about the final
evaluation. All examples share the original proof budget and deadline. On
incomplete proof omit the optional list. Never alter the issued moves or
grade an illustrated variation.

Show replies only before and immediately after the checking correction.
Use the legal replay for SAN and reject incomplete or duplicate lists.
Show up to three replies inline and the rest under Show details. Old
lessons without reply evidence keep their normal clues. Hide clues hides
all explanations and blue arrows while retaining the correction guide.
Recompute the visible step from the issued replay, including the actual
defense and final mating net. Comparison scores and move glyphs keep their
separate read paths. Saved game markup no longer supplies board clues.

### Conditional outcomes

After disclosure the first frame may include up to four `outcomes`. Each
contains `moves` (2–12 legal UCI plies including the issued correction),
`gain` from the learner’s perspective, and boolean `mate` and `engine`.
Chess verifies each example. The renderer replays it on private boards,
checks the root, counts captures and promotion gains and verifies the final
mate or positive material balance. Omit invalid or oversized examples.
Each result applies only to the shown continuation. An example cannot
establish a forced win, a unique defense or the evaluation of another line.

The background worker requests up to two Stockfish continuations at depth
14 for the position after a published solution move. Its dedicated lesson
socket admits one physical search with a five-second deadline and no queue.
A stalled lesson cannot occupy the Impact slot used for exchange qualification.
There is no fallback to another engine socket. Chess checks up to 16 plies
including the correction. Two quiet plies following a material gain suggest
an endpoint only if the gain holds through the end of the variation. Omit
a payoff beyond ply 12 instead of shortening it. The interactive
projection can try one nonblocking cache lookup by that exact FEN after
releasing the read transaction. A busy or missing cache leaves the issued
line and local Chess proofs available. The read never starts or waits for
an engine. Apply the same disclosure checks to every example move.

Show the full resolution by default on a disclosed correction. With examples,
Show details includes the original pattern and all verified legal replies.
Objective only hides moves, contrast, details and preview. Show idea adds a
recognition tip, Show moves opens the conditional lines and Count trades
restores the ledger. Keep this choice for the mounted decision across the
entire correction, including automatic replies, review and refreshed defenses.
Beyond the first ply, Show moves reveals issued progress only. Keep the
hint controls but omit example lines, previews and their trade ledgers.
A new decision defaults to full detail.
A changed ply or set of branches clears the selected preview. Selecting a
move opens a separate locked board and running balance without seeking,
grading, writing or changing the correction guide.

### Limits and failure isolation

The route and query together are bounded at 1 KiB. One optional reader slot
uses the existing two physical optional workers with zero queued work, a
250 ms total deadline and at most two million SQLite VM steps. The snapshot
reads only dataset identity, active Study identity where required, addressed
attempt or play and action, and the addressed correction. At most six
addressed selects for the correction and no writes. For a retained
tactics-play, capture the issued blind positions in that same snapshot.
Before encoding, check every move the lesson discloses against those
positions. Include the demonstrated line, trial and defense, both exchange
sequences and any king replies identified on a displayed board. Withhold
only an overlapping lesson. Check cancellation during traversal within
the original deadline. The attempt receipt and encoded correction
moves are each capped at 16 KiB, the play outcome at 1 KiB, the action at
64 bytes and the FEN at 256 bytes. Release the transaction before proof.
Use at most 50,000 shared budget visits, including up to 10,000 exchange
nodes, 12 demonstrated plies and 16 KiB of response data. Cancellation
retains worker capacity until physical completion. The explainer never calls
Queue, Learning, Catalog, Games, providers or an engine. No change to an
exercise source or detector requires a Study, grading or scheduling change.

## Queue summary

Study displays separate New, Reviews, Captured puzzles, and Game puzzles
counts from the Queue summary. Study commands carry the addressed issued work
identity for completion. Issuance, Current and opening command replies do not
read or persist a per-attempt count category. Existing saved attempts and
replayed opening receipts retain their original bytes.

Study continues with ready work after an accepted result. For transient preparation, writer or transport failures, the visible Study
controller retries the same addressed Next after 100, 250, 750, 1500, 3000,
and then 5000 ms between attempts. Each delivery has its own three-second
deadline; at most one delivery is in flight. Hide, coverage and an open action
menu pause retries; navigation, dataset or Focus change retire the old scope.
The accepted result remains visible with a nonblocking reconnect/preparation
status. Explicit retry remains for non-transient errors or a changed scope.
A lost Next never repeats an accepted Answer or opening Leave.

The browser holds the delivery slot through actual fetch and JSON completion,
including after a timeout, an abort or a remount. Current, Context, Next,
counts, correction counts and Add more have separate slots. A cancelled
display cannot authorize an old result. Read admission and transport share
one timeout. A busy automatic command slot never queues a later send. The
controller rechecks scope and visibility on its next scheduled attempt.
Background Answer, puzzle and opening journal recovery share one additional
slot. A busy or uncertain delivery leaves the envelopes available to Retry
saved command. Foreground play has independent delivery.

Add more retains its immutable dataset/day/request journal. An uncertain
submission replays the original POST; after acknowledgement it polls only the
addressed receipt (missing receipt reconciles using the original POST).
Transport or temporary service failure retries at 300, 750, 1500, 3000, then
5000 ms, only while mounted and visible, one delivery at a time. The existing
five-second command and one-second read deadlines apply. A confirmed terminal
unavailable, expired, paused or conflict receipt ends the request; it never
creates a fresh request automatically. Profile mismatch parks the original
intent until its dataset can be reconfirmed. This does not change allowance,
acceptance, or preparation policy.

## Lichess analysis

Local desktop Study shows **Analyze on Lichess** for a visible, accepted tactic
result. A full-line result exports the issued starting position and the entire
disclosed solution, including moves before or after the displayed decision.
A single-answer result exports its issued position and demonstrated move.
The link opens a new tab in the puzzle's orientation. When the encoded PGN
exceeds Lichess's inline limit, Study offers the starting position and a
download of the complete PGN for manual import.

Study builds the link from the already validated result of the current attempt.
It replays at most the published route limit of 1,024 plies using the board's
chess helpers. The export includes only the position, moves and standard PGN
headers. Blind Study, opening exercises, covered or stale results, and the
private web profile do not expose the link. There are no new API calls, storage
effects or pending commands. The browser only contacts Lichess when the link
is followed. Analysis failure leaves the Study result and its continuation
available.

## Tactical feedback titles

Current, Next and Answer carry no live Catalog title. First tactical
acceptance persists the issued assessment and its effects without a title.
Existing title-bearing receipts replay with their saved value.

For an accepted single-answer tactic, Study renders **Tactic** immediately
unless the receipt has a saved title. While that result is visible it can
read the title from `GET /api/study/tactic-title`, scoped to the dataset and
current attempt. The read has one dedicated slot, a 250 ms deadline and a
4 KiB title limit. It does not run for blind decisions or full-line puzzles.
A missing or failed title leaves feedback and continuation available. The
page cancels obsolete title reads, and a late reply cannot replace another
attempt's heading.

## Verified game departures

For an opening in Teach, correction or answered feedback, the visible board may
read `GET /api/study/game-departure?dataset=…&run=…&revision=…`. Study authorizes
the active issued step and the verifier supplies at most one dated move for its
card, position, answer version and current whole-book revision. The verifier
publishes its first unambiguous learner departure in its ordinary result write.
The offline schema-41 migration reads retained verifier records in 24-row pages.

On startup and after an authored-book change, the Games verifier revisits
retained game rows marked by a completed whole-book evaluation. A revision
change immediately invalidates the old cue. A separate background worker seeks
at most 12 rows per 15-second turn and publishes only if the authoring revision
and cursor still match. It stores its cursor with its cue updates so a restart resumes the
unfinished revision. Each turn uses the existing bounded book capture and one
archive mainline per selected row. Games supplies the recorded day and learner side.
Each publication uses zero SQLite lock wait and checks expiry before commit.
A failed turn retries after two seconds.
New, ambiguous or removed departures follow the current whole-book verdict.
The worker writes only cue columns and its cursor, with its own slot and no
dependency on the automatic Learning setting or the recovery worker.

The read uses one dedicated optional slot, the 250 ms server deadline and one
indexed latest occurrence ordered by archived source date.
An automatic Show or Replay produces no cue. For an accepted prefix, Study
checks the Play receipt for the immediately preceding run revision. Same-day ties use game identity then ply. A null,
failed or late read has zero Study effects. Only a displayed cue refreshes,
after five seconds. Leaving the step, hiding the page or opening an overlay
cancels its read. A red arrow and destination ring appear on the pre-move board.
When promotions share both squares, the prepared color outlines the narrower
red arrow. Blind prompts and routine playback carry no explanatory text.

## Position notes

After a tactic settles, Study checks whether its completed attempt has an
archived position. This check returns the address only. Opening the editor
reads the private text. The note is shared with Games at the archived
game and original ply. **Last tactic note** keeps the most recent eligible
position available after automatic advance. **Open in Games** inside the
note editor opens the recorded position. The note is optional presentation
context. Both Study reads check current blind positions, including either
ungraded comparison board. Hide an editor on a peer hint or visibility
loss while verifying its address, close it on overlap and keep unrelated
drafts. Grading never reopens a closed editor. Games retains direct access
to the archived note. Progression commands never read notes.

Both surfaces save the same note using its addressed revision and an exact
32-character request identity. A note is up to 4,096 UTF-8 bytes. Exact replay
returns the accepted revision. A conflicting edit preserves the draft for
comparison with the saved note. A request or note failure does not change a
Study grade, schedule, or Games replay.

## Deleted paths

The former Study editor, engine review panel, source-game reader, source-game
navigation button, and opponent-context fetch are removed. The explicit desktop
Study shortcut opens the [Openings-owned editor](repertoire-consistency.md#correcting-a-repertoire-move-from-study).
Its save toast appears after the existing dataset check. Replay and browsing
remain separate operations.

The opening wire has one run model: `run`, `revision`, `phase`, `role`, `index`,
`prompts`, `feedback`, `assessment`, and optional `guide` and `arrival`. It has no
rooted/full-route modes, Practice mode, Repeat command, claim windows or remaining
review counts. Opening Advance does not wait for Queue preparation or replenish
claims. Queue readiness is considered only when requesting the next exercise.

The former solution-controls portal, **Show solution** / **Back to result** toggle
and repeat-placement hint remain retired. The generic Replay component is for
explicit Games and Library browsing. **Review solution** is a distinct, read-only
walkthrough of the already disclosed, issued solution. Its local viewing position
does not update the play and pauses automatic success continuation only while
review is open.

## Sources, identity and recovery

On entry, Study reads Current. An empty Current calls Application Context for
the authoritative dataset before requesting Next. Each required read has a
750 ms server deadline and a two-second client deadline per delivery. The
server keeps one physical slot per reader, zero SQLite busy wait, a shared
two-million-step SQLite budget per delivery, and a 2 MiB response limit.
The browser retries typed HTTP 503 `view_unavailable` after 300, 900, and
1,800 ms. The retry allowance belongs to
that read and exhaustion exposes manual Retry. Hiding the tab or covering Study
cancels the delivery or delay, and visible, uncovered Study resumes with the
remaining allowance. Navigation and replacement cancel obsolete deliveries.
Invalid responses and other error codes go directly to the existing error
handling. These reads create no attempts, grades, or receipt effects.

Typed required-read failures carry a small `X-Tempo-Read-Diagnostic`
response header with the reader, failure stage, elapsed time, sampled SQL
steps, SQLite error code when available, and observed slot occupancy. The
browser bases retry decisions on the existing HTTP status and response code.

The board uses the issued practice color and accepts input while its
heading shows **Opening line**. Only the visible, uncovered board requests
the optional repertoire name for its dataset and run from
`GET /api/study/opening-label`. That read reflects the saved Catalog name.
The board refreshes it on return to visibility and ignores obsolete replies.
A failed lookup leaves the generic heading. Current, Next and command
delivery have no role in resolving names. The board ignores inline names in
retained views and receipts.

The Study page also reads Queue counts. Count polling is
visible-only, every 15 seconds, refreshed on focus and accepted commands; reads
are aborted on unmount. **Add more** is a separate Queue command with its own
request receipt. The application reads the saved opening move pause. These page
controls do not supply exercise content or grading facts.

Exercise commands are limited to ordinary `study/answer`, tactical
`study/puzzle-move`, contextual `study/opening-line`, and `study/next` at handoff.
Opening actions are Play, Reveal, Advance, Replay and Leave. There are zero
optional Games, provider, analysis or authoring API calls while practising.

The UI validates dataset/attempt or run/revision identity, command identity and
renderable positions/moves. It accepts the backend's assessment; it does not
reimplement FSRS, derive grades from roles, inspect retry spacing, or validate a
Queue claim window. An incomplete receipt remains retryable. Single-answer
feedback requires an explicit `display_move` belonging to its issued answers.

Durable journals preserve the original immutable command through lost replies,
reloads and navigation. New opening envelopes have local format version 2.
An exact accepted receipt for a retained predecessor envelope settles that
command and refreshes Current, without interpreting its retired view. A typed
terminal stale response also settles the obsolete command. This finite receipt
handling does not retain an old exercise interpreter.

Opening Leave retains its acknowledged handoff until Next resolves. Receipt
replay must cause no additional server effect. Showing or restoring feedback
sends no additional grading command. The learner's guided restoration uses an addressed Play command against the existing run revision.

Tactics checks a restored play's exact dataset, play and step in the journal
before enabling input. If a replay's fresh play read advances to a different
unfinished step, activation checks that step as well. An activation checks up
to three addressed decisions. It makes a bounded initial play read and at
most one exact replay and one bounded read per checked decision. A play read
observes settlements for its addressed play throughout the request. An accepted
Start preserves its receipt and prompts a bounded read of the exact returned
play before enabling input. A failed view read retries that address
without resending Start. If a Move settles while a view response is
outstanding, the per-decision read refreshes the snapshot without resending
the settled command.
If the play advances again after the third decision, the latest board stays
visible with input held and an explicit Retry. Catalog and unrelated recovery
stay available independently. Leaving cancels further addressed reads and
board updates while a sent command can still settle its journal. Retry
preserves the original saved commands.

## Verification

Use the affected Rust receipt, selection and migration tests and JavaScript
unit tests. Check layout and audio manually when those behaviors change.

## Card actions and marked review

**Bury**, **Mark**, and **Edit** address the scheduled card. An opening lead-in
can display a different reply without changing that address. Study validates
the issued run and revision or attempt, play, step and answer state. Card
titles, source labels and Queue selection provenance have no authority.

Bury binds the displayed local Study day before it closes presentation and releases its opaque lease without grading
unanswered work. Queue records a hold through the end of the server-local
Study day. The hold filters the prepared order, pending work, due and new
lanes and Add more. It invalidates the original build basis and preserves
the existing Learning schedule, pending obligations and introduction
commitments. Normal planning restores eligibility the next day. Counts inspect at most 10,001 candidates in each review window and report preparing when truncation and holds make the summary incomplete. A buried
reply can remain part of another exercise's authored opening context.

Mark records the exact issued content revision and keeps the current exercise
open. Repeated Mark commands share the same list entry. Done clears the mark.
Annotations survive Done and bind to the archived content revision. Card annotations and the existing shared game-position notes keep their own saved identities and editors. The
marked list uses newest-first keyset pages of up to 30 entries with opaque
list addresses. Card detail loads one addressed published route. Each card
can hold 4 KiB of explanation, 4 KiB of annotation text and 32 arrows or square
highlights associated with exact route positions. Study requests this optional
projection separately. Opening Study requests it while the actions menu
is open. The server returns notes and markings only for the
matching issued revision after its scheduled answer is shown. A failed read
leaves Study available and creates no accepted effect.

Visible marked detail, personal tactic edits and opening removal previews
share the workspace disclosure observer. Conceal the route, notes, previews
and dependent controls on invalidation or hiding. After a Study change or
return to visibility, reauthorize each addressed detail before redisplaying
it. Keep unsaved changes scoped to their original target. Recover pending
writes through their existing journals independently of display permission.

Opening the editor or reviewing a marked card that would disclose the active
scheduled answer or the visible blind opening prefix, including the same
position in another repertoire, requires confirmation and closes that
exercise before the answer is delivered. Confirmation binds the requested
view, exact authored version, dataset and issued activity revision. Study
keeps previous accepted moves and assessments. The existing Openings editor
opens at the scheduled card.

Personal tactic edits check current blind positions during preparation and
again inside the writer transaction before applying changes. Replacement
and removal also check the exact active attempt they would close. If the
command would disclose a blind answer or close an unanswered target attempt,
the writer returns `card_answer_hidden` with the addressed activity and
authorization token before any write. The user can authorize ending that
exact exercise, then retry the same saved command. A later blind attempt
requires its own confirmation.

Catalog saves a title-only change for the same published route and retains
the card identity, version, mark, annotations and Learning. The title change
is independent of the authored-PGN verifier. Move replacements use that
verifier and the current publication and retirement contracts. An explicit
replacement moves the mark and prior annotations stay with their original
revision. Explicit captures, including a puzzle saved from a Lichess URL,
are personal copies. Game-generated puzzles and provider packs are supplied
content. Catalog publishes the editor capability with the card independently
of annotations. Supplied tactic removal is permanent Queue eligibility state.

Card actions use the existing writer, its eight waiting admissions and
two-second claim deadline. Ordinary actions have a 16 KiB body and one
addressed card, one active exercise, and one receipt. Notes and list views
use separate immediately admitted physical slots, zero lock wait, a 250 ms
whole-operation deadline, a two-million-step SQL cap and the existing 2 MiB
response limit. Tactic replacement uses the existing 1 MiB authored-PGN input
limit, verifier admission and deadline and the 128-row publication budget.
Commands journal their immutable request before delivery and clear it after
the matching receipt. Bury confirms the calendar day after the submitted
Study day. An annotation save confirms the revision immediately after the
submitted revision. A staged repertoire reply replacement confirms a changed
line and a one-step revision change. Direct route edits confirm a changed line
and an advanced revision. Current direct route edits use `route_edited`.
Receipt replay creates no additional effects. After Bury acceptance, retry
uses Next if delivery of the new exercise is interrupted. Visibility and
unmount cancel disposable reads. Pending commands remain recoverable by
their own identity when a view closes.

Visible feedback reads only the addressed Study card notes. Refresh on a
Study change, return to the tab and every five seconds while visible. No
opening comparison or authoring request is needed. Marked details, puzzle
editing and removal previews share the visible workspace disclosure check
with card analysis. Conceal the old detail on invalidation and wait for its
delivery to finish before starting the next addressed read. Reauthorize
before restoring a draft. Neither a delayed read nor a refusal changes the
pending command or resubmits it.

## Captured and game tactic backlogs

Tactics offers **Captured** and **From your games**. They open the shared Study
exercise controller. An existing active Study exercise resumes first, including
an opening or a tactic from another source. Once it settles, the next request
uses the selected backlog. Leaving Tactics leaves the issued Study activity
available through Current. An accepted Edit opens the existing Study editor.
A saved Edit recovers through that same editor when a backlog is opened.

The controller sends an explicit `source=captured` or `source=games` on
`POST /api/study/next`. The same dataset and predecessor-attempt rules apply.
Omitting the query parameter selects the normal daily order.
The backlog has no daily-count polling or Add more control. Its Current,
hand-off, accepted-move and receipt recovery calls use the existing Study
contracts and visibility rules.

The ordinary Study summary reports separate captured-puzzle and game-puzzle
backlogs from Queue's authoritative source projection. Capture includes Puzzle
Rush and other manual captures; titles, URLs and PGN tags do not classify a
card. A learned puzzle belongs to the ordinary scheduled-review count when due.
Show the latest matching totals even while preparation is incomplete, with an
updating indication. A failed refresh retains the last reported totals marked
as updating; an absent matching snapshot shows an updating placeholder, never
invented zeroes. Provisional or stale totals do not prove that Study is complete
and do not replace the existing fresh-count and command-admission checks.

A puzzle accepted through PGN Capture goes to the front of Study and Captured
practice when it is active, unheld, unissued, and unscheduled. The newest
eligible capture goes first in ordinary Study and Captured practice. An active
exercise resumes before it. The next unissued member of a grouped opening pass
may be replanned. Explicit opening focus keeps its opening-only scope. Capture
commits with its exact receipt and published puzzle version. Replaying the
receipt adds no work. The priority offer consumes no daily slot and advances
neither the ordinary mix nor spaced retries. Bury or an ungraded close releases
that one-shot priority. The puzzle remains in the Captured backlog, subject to
its hold. A fresh PGN capture can restore priority as soon as the hold expires
or promote an existing ungraded reservation. A first accepted grade for the
same puzzle replaces any unissued capture priority with its Learning schedule.
When these priority offers are exhausted, Captured practice resumes
with the oldest due card, then the first unseen card by stable identity. A saved capture takes precedence over a recorded game
occurrence. Capture acceptance and replacement preserve capture membership.
The Catalog's published game and ply identify game tactics. Includes eligible
retained single-answer and full-line tactics. Titles, source links, Games jobs,
provider availability and detector findings cannot supply eligibility.
Reservations, retirement, quarantine and holds remain in effect. A daily
introduction limit does not cap explicit additional work. A card already
offered by the daily plan settles its own slot through the normal Queue
operation.

Queue seeks its transactionally maintained source index on the existing
prepared card projection, after checking projection readiness. The request
seeks at most one priority capture, one due card and one unseen card. Held
cards wait for the projected hold to expire. The daily Queue worker releases expired projected holds in batches of
32. An outstanding expiry for the requested source yields preparing until the
worker refreshes it. No card content is hydrated until one target wins. Selection obtains the ordinary addressed lease, invalidates any
incompatible daily order and issues one Study attempt in the existing writer
transaction. The source is absent from the issued activity and has no
authority over Chess, Learning, or receipt replay. A lost issuance reply
recovers the current attempt. Terminal assessment and retries use the ordinary
Study commands, with no second grade or separate backlog progress state.

Schema 67 adds the source projection offline. It recovers captures from
retained accepted capture receipts, repair receipts and legacy capture
priority. An older replacement with no retained capture link cannot be
reclassified. Game membership comes from recorded publication occurrences.
The migration preserves issued exercises, receipts and Learning records.

## Move glyphs

The shared board anchors badges to the shown move's destination. Checkmate
comes from the legal result on the displayed board. Study and packs display
the badges after the solution is open. An opening step must have a settled
play or reveal receipt at its exact revision. A hidden, covered or obsolete
review cannot update the displayed decision.

The optional move-glyph read authorizes one addressed decision in its owner,
then uses the resulting pre-move position and UCI move to look up the display
projection. It uses the dedicated optional reader and returns compact typed
glyph identifiers. The lookup may be empty. Current, Next, moves, grading,
receipt replay and continuation do not wait for it. The browser has one
request per visible decision and aborts or ignores obsolete responses.

Study's optional game comparison can show the scored source-game move on any
visible settled tactic result, including Reveal, success, and a later miss. The
game move and engine preference come from the saved frame for the issued root.
A submitted score belongs only to a missed root decision. The optional
lesson supplies the board clues independently of those scores. A source-game
row with the same scored move may represent the root submission without
duplicating its blunder badge.

Tempo uses the Lichess artwork and notation with these display rules:

- A legal mating move gets the checkmate badge from its displayed board.
- A saved move gets an advantage badge at absolute White-relative scores of
  50, 150 and 300 centipawns, or the winning badge for a forced mate. Actual
  checkmate takes precedence on the board.
- The blunder badge requires a loss of at least 30 percentage points against
  the best move in the same completed search frame. Use mover-relative
  centipawns clamped to ±1,000 in `100 / (1 + exp(-0.00368208 × cp))`.
  A forced mate maps to 100 or 0 for the mover.
- The only-move badge applies to a sole legal move. Otherwise require all
  legal roots, a best move at least equal, and a drop of at least 20 points
  for every alternative. An equivalent move or another winning move
  disqualifies the label.
- A sacrifice badge requires a sound published solution move that offers the
  piece taken by a best or equivalent defense. The defense must take a moved
  piece or use a new geometric attack on a stationary piece. The move must
  incur a material cost that persists after the mover's next best response
  or ends in mate for the mover.
  A centipawn difference within 30 or a forced mate for the same winner
  counts as equivalent for only-move and sacrifice checks.

The host annotation batch reads normalized published moves through Catalog
and full-line Store. A normalized position shares one completed root frame
across publications. A sacrifice check also uses the exact move and the
matching engine's best defense. Unfinished checks can be reconsidered on a
later sweep. The batch writes only its evidence, sacrifice proofs and cursor
through the normal writer. It has its own owner-only socket and a separate
physical engine slot, so Capture verification and game qualification have
independent admission.

Run the following against a served disposable copy first. The status read
shows its checkpoint and cumulative visits, calculated frames, cache hits
and retryable visits by source. These are worker counters, so a repeat sweep
can count a position again. Drain runs through the current sweep and
watch revisits new, revised and previously unavailable positions after
each completed sweep.

```sh
tempo-tactic-worker glyph-status DATABASE
nice tempo-tactic-worker glyph-drain DATABASE STOCKFISH
nice tempo-tactic-worker glyph-watch DATABASE STOCKFISH
```

## Personal opening mistake notes

Study discloses the accepted legal Play at the current correction revision,
including a missed prefix. The note owner uses the issued repertoire, practice
color, canonical position and wrong UCI. It checks that the current published
answer still excludes that move. Reveal, an ungraded mix-up, a blind retry and
an advanced correction provide no mistake address. Browse checks the same
published answer and Study disclosure before looking up an explicit move.
Notes survive route edits and renames. A move that becomes correct suppresses
its note until it is wrong again.

The editor reads one optional note after the miss or when a Browse entry opens.
It cancels obsolete reads when the editor closes. The explanation appears with
the correction. Drawing uses the position after the mistake. The editor allows
4096 UTF-8 bytes and 32 arrows or circles. The note save route admits up to
32 KiB of JSON to accommodate escaped text. Save compares the expected revision.
Deletion saves an empty value with a new revision. An immutable request ID
recovers an accepted write before checking the current correction. The browser
retains an uncertain command for explicit retry. A conflicting edit shows the
saved value alongside the draft. Neither note delivery nor the editor owns
Study progression, grading, Learning or Queue effects.

Explicit PGN transfer reads a single disclosed published repertoire snapshot.
It admits at most 512 lines, 4096 plies, 512 saved revisions, 128 live notes
and 1 MiB of JSON. PGN processing in the browser accepts up to 2 MiB and 128
nested variations. The merged download is also limited to 128 distinct notes.
The export renders canonical routes as games and attaches
a comment to the first matching repertoire reply. The directive identifies
the alternative move from the parent position. Drawings refer to the resulting
position after the alternative.

```pgn
1. e4 {[%tempo_mistake d2d4] Remember the e-pawn first. [%cal Rd4e5] [%tempo_end]} *
```

The importer reads conditional comments across games and variations. Preview
reads only the supplied position and move pairs, independently of export size.
An explicit annotation download reads notes for the uploaded PGN's parent
positions, then inserts comments into the original document in the browser. Ordinary
comments and branches remain in the source PGN. Preview compares addressed
notes in the chosen existing repertoire. A confirmed import applies all changes
and the request receipt in one transaction. A stale revision, illegal move,
protected position or missing published answer rejects the batch. The command
writes only notes and the receipt. Import admission allows one 1 MiB delivery
with a ten-second deadline, using the existing foreground writer. Optional reads
use the shared 250 ms and two-million-step read budget. The HTTP adapter
reserves the Study card notes reader before accepting up to 1 MiB of preview
input. Body, snapshot, position checks and encoding share its deadline. This
preview never takes import capacity. A second preview or an expired one
receives 503. Invalid input cannot spend an import receipt.

While a file preview is open, only the current file's addressed read supplies
conflicts and saved annotations. Clear them on peer changes, hide or dismissal.
Keep the uploaded input across visibility changes. Recheck on return and
every five visible seconds. An explicit replacement download verifies the
saved revisions and notes again before merging. A refresh cannot download,
submit or retry. Pending imports retain their original request and remain
recoverable independently of the preview.

## Contrast training

A comparison is its own exercise. Daily Study may include one after ten
ordinary completed cards, up to five new pairs per local day. Focus, active
attempts, opening passes and immediate work take precedence. Review similar
positions offers misses-only practice for eligible pairs. Both boards face the
learner. The issued left/right order survives navigation and reload.

Play either board first. The first legal move locks without grading feedback.
After both moves, gold marks differences and green marks the repertoire moves.
Passing requires both. Play every missed move correctly before continuing.
A comparison changes only its pair schedule. Ordinary openings still use their
contextual route and keep their own retries. See [operation details](contrast.md).

### First visit and focused opening recovery

- An accepted line save may offer its exact dataset, repertoire, color and
  line to the existing study chooser. Editing the draft invalidates the
  shortcut. Starting learning remains an explicit command. A completed
  selection can launch Drill with the same scope when the current focus
  matches. A first blind Drill miss or reveal schedules Again. Correct
  moves leave Study unchanged. Color and selected Drill both bind pending
  commands and accepted receipts to the issuing dataset.
- A completed or retry-blocked saved line stays selected until the learner
  chooses a destination. Continuing in the repertoire starts the same
  repertoire and color without a line. Daily Study stops the addressed
  line. Retry an uncertain change, including an incomplete success reply,
  once with the original request. If still unresolved, keep Retry continuation
  in the mounted Study view even when a status poll shows a new selection.
  Retry only for the original dataset and only while the original Start
  journal still matches. Reload uses Current then ordinary Study resume.
  The existing Start journal remains available through Learn a saved opening.
  After a confirmed receipt, send Next immediately with the dataset and a
  `handoff` containing `day`, `request` and `destination` (`repertoire`
  or `daily`). Preparing or interrupted selection retries only this Next.
  Status, availability and titles cannot authorize or suppress delivery.
- Queue checks the dataset and one latest focus row inside Next's immediate
  transaction before resume, lease or charge. Today's matching request
  must be active for a whole repertoire or stopped for Daily. Even a newer
  start followed by stop invalidates the handoff. A selection conflict
  returns 409 `focus_changed`, writes nothing and ends retry. Refresh the
  controls for a new choice. Ordinary Next keeps its existing behavior,
  including current-attempt recovery on reload, slot limits and retry spacing.
- A fresh launch receipt supplies the initial opaque request identity only
  for retry comparison. The matching status read must not retire a pending
  Next. A different request, ended focus or dataset change still fences the
  old retry. Status and availability each allow one disposable retry via
  the standard visible read policy. Study unavailable permits two automatic
  Next retries at the existing delays before offering manual retry. A retry
  does not post a second assessment.
- In a settled teaching prompt show the issued SAN and source and destination
  squares with the board arrow. Blind prompts never use this text. The
  Actions menu still owns commands. Spar starts at move one and a departure
  begins free play. Its named-line progress uses the issued game route.
- Choosing a start in Capture puzzle edits only the current input. A single
  main line of up to 8 KiB and 256 half-moves can be previewed locally with
  chess.js after import detection. Choosing a move generates a generic PGN
  starting at its pre-move FEN with the remaining main line. The original
  can be restored before saving. Other imports retain the original path and
  existing 1 MiB limit. Preview does not publish, grade, or start an engine.
  The capture service still verifies the submitted PGN. Pending captures
  retain their exact journal and receipt recovery.

## Study card analysis

Each Study mode supplies a decision address, disclosure state, completion rule
and the existing assessment command for surrender. New modes must supply all
four and exercise the mounted analysis controls. Openings use run and receipt
revision, tactics use attempt, and comparisons use pair attempt. A tab retains
one completed address for its dataset in session storage. Completion requires
any owed correction. An assessed intermediate opening target can complete
before the end of its run. Selection, Bury, and Leave alone never set history.

Analyze this card confirms surrender before revealing a blind decision. The
normal assessment journal settles first. Comparison surrender preserves played
moves, fails the pair once, and requires actual moves on unresolved boards.
Manual practice supports confirmed surrender. Analysis remains unavailable there. Back to Study resumes owed
correction. The analysis board never submits Study moves.

GET /api/study/card-analysis takes dataset (at most 128 bytes), kind, positive
id and opening revision. One visible request per workspace. Retire the
display on a Study change or hide. The shared disclosure observer checks
every five seconds while visible. Reauthorize on return, invalidation or
changed disclosure basis, including after a previous refusal. Recheck
the addressed decision before restoring the board or external handoffs.
Abort disposable work on exit. The optional reader has two workers,
zero waiting places, a 250 ms deadline, 2 million SQLite steps and a 2 MiB
response ceiling. Read one issued exercise and its disclosure evidence, active
blind positions and up to two current editor addresses in one read transaction.
No writes, selection, grade, PGN parsing, provider or engine calls. Return the
issued route through the tested move for openings, the accepted solution for
tactics, or both issued comparison decisions. Retained exercises without arrival
history begin at the first issued position. A missing version match omits editing.
Use existing authored-content preview, version validation and command journals.
Personal puzzles support deletion, shared puzzles support removal from Study.

An overlapping protected route returns only withheld status and dataset.
Surrender applies to the active prompt only after explicit confirmation.
Reading fails independently of accepted grading. Retry the read without
resending the answer. Optional analysis tools run only in the visible workspace.

Library retains the issued address when Study analysis supplies an authoring
draft. This includes an existing repertoire destination and a parked draft.
Authorize the original decision before displaying its moves or dependent
controls. A saved Study draft from an older release can lack that address.
So can a saved Browser draft from before that release distinguished targeted
Study edits from independent authoring. Keep those drafts parked until the
same dataset reports that it has no protected position. New independent
Browser drafts carry an explicit empty address. Pending save recovery does
not depend on a display decision.

A visible report retires its display on invalidation. A client timeout can
finish the UI wait while a fetch or JSON read is still settling. Hold that
subscription's delivery slot until settlement, then combine pending hints
into one visible refresh. Closing the subscription prevents a new delivery.

The shared observer and addressed card reads retain their delivery slots
across navigation. Returning to the same address waits for the previous
fetch and decoding within the new read's one-second budget. A different
revision is independent. Only the outstanding delivery is retained, never
a previous answer or authorization.

### Confirmed commands with unavailable detail

After verifying an exact Study replay, or committing a pack or game puzzle
Start, a withheld or unavailable projection returns HTTP 200. The response
contains only the dataset, `accepted: true`, the reason in `code` and the
address below. The reason is `opening_answer_withheld` or `view_unavailable`.
Independent detail requests can still receive a refusal.

| Command | Address |
|---|---|
| Answer | attempt |
| Study puzzle move | play and step |
| Answer or puzzle correction | activity and step |
| Pack or game puzzle Start | request and play |

Only a match confirms the pending command. Keep an unresolved intent on
transport failure or a malformed receipt. Load Study through Current and
Practice through the confirmed play. A failed read cannot justify a new
grade or another Start.
