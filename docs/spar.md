# Spar v1

Spar is an independent saved standard-chess game. The named line is authored
by the user and associated with a repertoire of the selected learner color.
A named line can be entered manually or saved from a disclosed standard-start
repertoire prefix. Both sources use Save line. Openings supplies legal next
moves and an opaque basis for the current addressed authoring revision and
Study disclosure snapshot. The picker requests the prefix projection, which reads
indexed membership and legal continuations without loading example routes or labels.
Application composition rechecks this basis,
disclosure and exact prefix membership in the Save line transaction before
Spar writes its line and receipt. The picker and Browse shortcut share the
same naming and confirmation screen. A disclosed prefix may end immediately
before a withheld reply. A changed basis requires a fresh lookup;
the name and requested prefix remain in the editor, and an unavailable prefix
is hidden until verified. A previously accepted receipt replays independently
of current disclosure. Manual authoring remains available for user-supplied
legal routes.

Spar snapshots the line at Start. Editing and removing a line affect future
Starts. A learner deviation or exhaustion of the selected moves permanently
changes the game to free play. The first scripted White move is part of Start
for a Black learner.

## Operations and ownership

| Operation | Owner and permitted inputs | Read/write set and lifetime |
| --- | --- | --- |
| Browse | Spar, dataset, color and page cursor or game ID | Metadata, indexed line/game rows only, at most 51 lines and games per page. Repertoire choices are separately queried from Openings by the UI. |
| Save/remove line | Spar with legal Chess route and addressed Openings identity, expected line revision and request ID | Metadata, addressed named line and repertoire existence, Openings authoring revision for the comparison basis, one line row and receipt. A picked prefix additionally reads the addressed published route index and current Study disclosure facts through the application authorization callback; no Study state changes. Name 128 bytes, line 1–64 plies, canonical UCI. |
| Start | Spar, dataset, request, exact saved line color and expected revision | Metadata, one line, one new game and receipt. No repertoire comparison, model or engine calls. |
| Move and finish | Spar, dataset, request, game, expected revision, legal move or result action, optional timing | Metadata, one game and one receipt. Chess validates the route and terminal state. No external operations or unrelated writes. |
| Opponent | Spar, dataset, request, game, expected revision | Read one game and receipt. For a scripted move use the snapshot. For free play call Maia with only the standard-start route. Validate a complete legal probability distribution and sample proportionally. Apply one move and receipt with the same revision fence. |
| Evidence | Analysis, immutable committed learner position and move, algorithm version | Optional addressed evidence lookup and insert. Application validates dataset and committed position before persistence. No output is displayed in play. |
| Report | Spar and Openings/Analysis, completed game and saved basis | Read one immutable game, one authoring revision, addressed current reply and exact-route membership, up to 128 plies of mate-in-one evidence, and one saved report. Save once by game and revision. |

The game's stable identity is the Start request. A successful command returns
its request, dataset and original accepted response. A revision cannot be
applied twice. No command is assumed accepted based on a browser timeout.
Spar gameplay and named-line commands use the durable writer with a two-second
admission bound and a 250 ms transaction work deadline. Evidence and legacy
report requests share a 250 ms limit across their read and publication.
Their optional writes wait behind ordinary work, use zero SQLite lock wait,
and have at most 25 ms before commit. Expiry, caller loss and writer shutdown
can veto an unfinished publication during SQL or at commit. SQLite reads use the bounded optional
read executors and serialized response budget. HTTP command bodies are
bounded to 16 KiB. Evidence and report requests are bounded to 2 KiB.
Full routes are bounded by Chess's 1024-ply route limit. At the limit the
game remains replayable and can be ended early. Retained games, lines,
receipts and evidence migrate additively at schema 105. Schema 106 adds review
generations and observations without rewriting any retained record.

Maia's already-owned dynamic route operation admits one physical request,
has an eight-second whole-operation deadline, a 16 KiB response limit,
shared model-process lock, verified weights and two Torch threads. It returns
busy/unavailable/terminal explicitly, with no alternate policy. A saved
prediction may be used only under Maia's existing exact recent-history
cache contract (eight positions, 1500 input profile, verified 5M weights).
Each accepted model ply records the adapter/profile identity, distribution digest, random draw and chosen probability. This profile
does not establish a bot Elo. The user move has its own commit before model
invocation. Inference performs no write transaction. Revision and dataset
fence duplicate, late and concurrent model deliveries.

Chess defines checkmate, stalemate, insufficient material, fivefold and
75-move automatic draws, plus explicit current-position threefold and
50-move claims. Resignation is a game result and ending early remains
unfinished. Timing is client monotonic elapsed milliseconds while the
learner board is interactive, bounded to one hour. Resumed/hidden decisions
are interrupted and malformed/absent observations are unknown. Timing is
stored with the accepted learner move.

## Review basis and limits

The saved line records the Openings authoring revision at its last save.
A game snapshots that basis. Comparison is available only when the report
read snapshot has the same revision. Changing unrelated authoring may also
make a comparison unknown under this conservative v1 basis. At a learner
position, current published single-reply evidence must be unique, valid and
unheld. Canonical position identity supports transposed learner replies.
An opponent continuation uses exact standard-start published prefixes.
No transposed continuation is inferred. Missing, ambiguous or changed
evidence is unknown. Known opponent continuation absence is an observation,
and the learner mismatch is a separate kind of finding. The first known
learner mismatch records if earlier positions were unknown. Saved report
findings include pre-move ply and relevant reply version. Replay and manual
position analysis remain available if a report fails.

Spar only checks confirmed exact mate-in-one opportunities in v1. The pure
Chess proof enumerates every legal mating root. Evidence is keyed by game,
ply, canonical position, played move and algorithm version. The UI starts
at most one optional evidence request after a newly committed learner move.
Retrying an uncertain receipt refreshes the game without offering evidence. A
busy lane drops disposable work and the report can check missing positions.
The report caps scanning at 128 plies and declares partial results or
unavailable status. Legacy exact mate-in-one and repertoire comparison reports remain available independently of the richer review described below.
The existing Games publication path can create Study work, so Spar retains
its own games and evidence. No archive import, Study attempt, Queue
membership, Learning transition or puzzle publishing is part of Spar.

Before returning a saved repertoire report or publishing a fresh one, Spar
identifies the compared positions within the first 128 committed plies.
The learner verdict covers that side through its first departure. An opponent
membership verdict covers the exact prefix through the last comparison.
No departure covers all compared moves. An unknown verdict confirms no
move. Independently, every reported exact mate contributes its position,
including when both repertoire results are unknown. Later unassessed
positions do not block access. Application composition checks against current
Study disclosure facts in the same read snapshot. A matching position
withholds the report with HTTP 409 and `opening_answer_withheld`, including
when a no-departure verdict would confirm a move. Fresh publication checks
the same positions again inside the addressed writer transaction. When a
competing report wins publication, the caller makes one fresh read of the
winner under the original deadline and checks its own compared positions.
A missing winner or exhausted deadline yields unavailable. A saved
report survives withholding and reads resume after settlement without a
write. Played-move replay stays available. Game receipts and replay omit
the line length, saved moves, free-play indicator, model provenance and
departure verdict. Only the stored game needs those facts for gameplay. This
projection also applies to old receipts without rewriting stored records.

A separate read with departure=true checks the addressed finished game's
issued line through the first departure or the last matched move, up to
64 plies. A match with a blind position withholds only this note. The list
checks each of up to 51 lines independently and keeps the name, revision
and game choices available even when the moves cannot be shown. An open
editor retains its draft privately until the same revision and moves are
authorized again. The list and note subscribe to Study changes and recheck
every three seconds while visible. Neither read starts a review.

When the line extends past the fixed eight-ply exclusion, the engine's
coverage numbers can confirm the matched prefix. Check through departure
or the last played line move even when there are no highlights.
Engine status checks its own six selected moments and the positions
before each move in returned mate, material and engine lines. The reader
checks cancellation during replay and permits up to 1,024 positions across
the selected proofs. A match withholds this status independently of the
repertoire report. Status reads cannot start a job or mutate a game.

## Retained report bounds

The legacy report and the engine review status both encode the HTTP body
under the optional reader slot, cancellation signal, deadline and 2 MiB
JSON cap. Publication reuses the encoded legacy bytes. SQL checks byte
length before returning any stored report or report-side game payload
(2 MiB each), exact mate evidence (16 KiB per ply, up to 128 plies) or
engine observation (256 KiB per ply, up to 128 plies). The observation
limit allows four 64 KiB companion frames for the combined evaluation,
mate, material and metadata fields. Oversized material yields unavailable
and remains stored. No recomputation or replacement occurs on that error.

The legacy endpoint normally uses one snapshot with two million SQLite
steps. A publication conflict allows exactly one additional addressed
snapshot with the same per-read cap, at most four million reader steps
total. Both reads, their encodings and the single optional write share
the original 250 ms deadline. The writer still has at most 25 ms and one
addressed game, one insert attempt and the current disclosure authorization.
A saved hit needs no writer. Engine status and evidence each have one
reader budget. Evidence returns a fixed completion acknowledgment.

## UI operation scope

The Spar page reads application context, the addressed Spar list and
replay, and the existing color-filtered Openings repertoire catalog while
the line editor is visible. Catalog pages return up to 50 saved repertoire
names and identities for the selected color, independently of active Study.
Selecting a repertoire and saving manually supplied legal moves requires no
Study disclosure facts. The saved-prefix picker separately requests the current
prefix, aborts superseded lookups, clears the board on visibility loss, and
rechecks it on return. A withheld continuation remains protected. Durable
learner actions use a dataset-scoped session journal and exact request
recovery. Opponent delivery is separate from user acceptance. After a
delivery failure the page rereads the game before retry. For a visible active
opponent turn, the browser retries automatically after 1, 2, 4, 8 and then
10 seconds per unavailable outcome. It retains one exact command identity
for each continuous retry loop scoped to the dataset/game/revision, and at
most one delivery and one retry timer. Hiding pauses new work. Returning
first reloads the game through a separate read so an already committed
move is visible even if the old response has yet to arrive. This includes
returning during a retry delay. Keep the original deadline for that turn
and wait only the remaining time after a successful unchanged reload.
If that read fails, stop retries and offer saved game recovery. The
opponent command has a 12-second client deadline. Across visibility changes,
timeouts and remounts the whole page admits just one physical opponent
fetch including its decoder. A busy retry waits for the next visible
backoff and rechecks the current game. Evidence has its own three-second
attempt and slot. Drop an offer if an earlier one is still settling, even
from another game. Neither slot gates a learner move, Finish or game reload.
A changed revision, completed game, pending learner command, or leaving the
game cancels the loop. If an uncertain outcome cannot be reconciled, the
stale board closes until the saved game is refreshed. Finish remains
available during model work. The game ID/revision fence applies to late
responses. The replay analysis panel mounts only after a game is complete
or ended early and the user opens a position. No analysis result or source
panel is present during play. Disposable list/replay/report/model deliveries
are aborted on scope departure. Physical model admission is retained
until the subprocess exits.

A visible finished game rechecks both reports independently by dataset, game and
revision three seconds after each delivery. A Study change hint or visibility
loss clears the report and cancels its delivery. Returning to the page or
receiving a hint while visible requests fresh authorization. There is one
in-flight delivery and one timer per report. A refusal clears only the continuation
supplied by that report. Leaving the game removes the listener,
timer and channel. A late response cannot restore a withheld verdict.


## Rich review

A finished or ended-early game can request an explicit review start. The
separate status read returns saved coverage and highlights from addressed
observations. The legacy repertoire comparison and exact mate-in-one report
remain independent. The review job can be offered one already committed ply
during play; its results are hidden until the game settles. It admits one physical background job, with no queued active-ply work and one
finished-game wait slot bounded to six seconds. Application composition offers
work only on the first successful Spar command commit. An exact receipt
replay returns the saved response without offering another review or taking
a report slot. If the process exits after acceptance but before automatic
review, the explicit finished-game review starts from saved observations.
Reopening a finished game reads its saved generation. With no prior
generation, choose **Start analysis**. A pending review is polled without
a second start. Choose **Retry analysis** to retry a partial generation.
An exact retry names the generation to prevent duplicate starts. A process
restart interrupts a pending generation and the next explicit start continues
from the saved observations. Active-game observations fence against the exact
committed position and move; finished review writes also fence game revision,
generation, process and dataset. A completed observation survives a failed
recheck of an optional section. No review job scans the archive at startup.

The zero-based first eligible evaluation ply is max(8, first unscripted ply).
Ply 8 is White's fifth move; a named line of length 9 ends immediately before
Black's fifth move (ply 9). A deviation at ply 11 sets the cutoff to ply 11.
An earlier deviation leaves the fifth-move cutoff in place. Short games may
have no eligible moves. Exact short-mate and ordinary material checks still
inspect learner positions before the evaluation cutoff.

Stockfish's companion compares every legal root from one common completed
MultiPV frame, using one thread, 16 MiB hash and the existing quick profile,
depth 6–12. The input is the exact reversible history since the last
irreversible move and the committed position. The companion verifies the
history reaches that position. Its existing 1 KiB request and 64 KiB response
bounds apply, and an oversized history returns unavailable. The root frame
must include the played move, every legal root exactly once, a compatible
engine identity/depth and a legal best-root move. Quick evidence may contain
only the root. The optional illustrative continuation for up to six significant
moments uses a separate exact depth-14 restricted search with the same engine
identity; its depth and coverage are distinct from the original comparison. Scores are
White-relative on the wire and compared from the mover's perspective. A
100 CP local loss or worse typed mate outcome qualifies as a turning point;
this starts above Tempo's existing 30 CP equivalence band and selects sizeable
local losses. A change in distance to the same forced mate is not treated as a
centipawn loss. A conversion label requires an adjacent Maia loss and a learner
move within 30 CP of the locally best score with at least 150 CP advantage,
under the same engine identity and completed depth. This is local evaluation
evidence, with no claim about the cause of the mistake. Adjacent same-mover
losses within two plies collapse to a highlighted episode. The report selects
at most six highlights and keeps the full game replayable.

Chess detects exact shortest mate-in-one and mate-in-two roots using the
existing all-defense puzzle proof. Confirmed material findings reuse the
ordinary clean capture, fork, pin, skewer and discovery candidates and the
shared Games material selection and final legal safety checks. The relevant
material proof receives all legal roots scored independently at exact depth
14 using the same history and engine identity. Each root result checkpoints
the addressed material frame. A change of engine identity discards the
incomplete frame. The report confirms a material miss only when the
complete restricted comparison and applicable legal proof settle. It retains
the engine identity, full frame, proved route, forced plies, accepted endings and roots, payoff gain and clean flag, motif arrows, and detector and qualification revisions.
The separate exchange-history qualification family is unsupported here and
reported as such. Exact mate proof takes precedence over material. One
highlight can contain evaluation and tactical proof; the mate-in-one record
and new shortest-mate evidence share the same replay address.

The initial scan inspects up to 128 game plies. Its 180-second deadline starts
before slot admission. It admits one engine request at a time and waits
100 ms between requests. Each
quick engine search has a 1.5-second deadline; each restricted root search
has a five-second deadline. The three-candidate-per-generation qualification
budget prioritizes the least recently attempted candidates, then the largest observed losses, and does not claim
complete material coverage when work remains. Proof deadlines begin before dispatch. The single admitted job owns one proof thread at a time, checks the absolute deadline at thread entry, and retains its slot through the thread’s return. The existing Stockfish companion retains physical search
admission through cleanup. Manual analysis can preempt report dispatch
through the existing explicit reservation. The client waits for cancellation acknowledgment until its request deadline. After that deadline the companion still owns its physical search permit until cleanup finishes; an intervening foreground request can receive Busy.
Review generation claims, observations and terminal markers use the shared
optional writer with at most two seconds for admission, zero SQLite lock wait,
and 25 ms before commit. Store checks shutdown and expiry during SQL and at
commit. Each read, queue admission, and write uses the earlier of its
local limit and the remaining job budget. The last three seconds are reserved
for recording terminal status. If finalization expires, the pending generation
reads as interrupted once physical work exits. An unavailable dependency or
interrupted run permits retry. Settled coverage of the first 128 plies of a
longer game reports capped. The UI displays this limit and omits the retry
action. A cold mount reads the saved review before considering admission.

Review has no game archive intake, publication, Queue or Learning operation.
Reads are limited to the dataset, addressed Spar game, existing run and
bounded observation rows. Writes are limited to the addressed generation and
one observation at a time. Stockfish and Chess proof work occur outside the
write transaction. The report status and replay remain available if the
companion or material proof is unavailable.


Native sample on Mac15,12 (arm64, eight logical CPUs, 24 GiB memory) using
Stockfish 19: the 18-root Black-to-move promotion sample completed at depth 10
in 484 ms, and its full depth-14 restricted-root comparison took 6,629 ms.
The 12-root White-to-move capture sample completed at depth 12 in 408 ms,
and full restricted comparison took 4,089 ms. The played promotion was
best-scored under both frames. The missed rook capture lost 454 CP in the quick
frame and 442 CP in the stronger restricted comparison. Both classifications
agreed at the initial 100 CP threshold in these two samples. This small
sample cannot establish the shallow scan's false-negative rate.

In a second native load sample on the same host, both candidate worker
and native Maia fixture tests executed on disposable profiles. The two
complete quick frames (18 roots at depth 10, 12 at depth 12) took 480 and
477 ms; individual depth-14 restricted-root comparisons for all those
roots took 7.800 and 4.746 s. The native Spar opponent command took 0.207 s
with that engine workload, versus 0.126 s in its earlier standalone sample.
The registered schema-105 predecessor was probed only through its read-only
Study GET: 12 baseline requests all returned 200 (median 1.9 ms, max 36.7 ms);
24 while the disposable Stockfish and Maia tests ran all returned 200
(median 2.1 ms, max 6.9 ms). The ordinary local boundary suite was also active.
This is a host observation, not a guarantee or a live acceptance/grade test.
The separate disposable mounted Study regression compares actual issuance and
durable grade effects while the Spar and report lanes are held.
