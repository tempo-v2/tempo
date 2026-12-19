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
Spar uses the existing durable writer with a two-second admission bound and
a 250 ms transaction work deadline. SQLite reads use the bounded optional
read executors and serialized response budget. HTTP command bodies are
bounded to 16 KiB. Evidence and report requests are bounded to 2 KiB.
Full routes are bounded by Chess's 1024-ply route limit. At the limit the
game remains replayable and can be ended early. Retained games, lines,
receipts and evidence migrate additively at schema 105.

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
at most one optional evidence request after a committed learner move. A
busy lane drops disposable work and the report can check missing positions.
The report caps scanning at 128 plies and declares partial results or
unavailable status. Broader tactics and Stockfish qualification are skipped.
The existing Games publication path can create Study work, so Spar retains
its own games and evidence. No archive import, Study attempt, Queue
membership, Learning transition or puzzle publishing is part of Spar.

## UI operation scope

The Spar page reads application context, the addressed Spar list and
replay, and Openings choices while the line editor is visible. Openings Browse
returns up to 50 choices for the selected color and binds pagination to the
current disclosure basis. While Study protects a position, the repertoire
selector shows a generic label because an authored name can contain the
answer. The picker requests the current prefix, aborts superseded lookups,
clears the board and labels on visibility loss, and rechecks them on return. Durable
learner actions use a dataset-scoped session journal and exact request
recovery. Opponent delivery is separate from user acceptance. After a
delivery failure the page rereads the game before retry. Finish remains
available during model work. The game ID/revision fence applies to late
responses. The replay analysis panel mounts only after a game is complete
or ended early and the user opens a position. No analysis result or source
panel is present during play. Disposable list/replay/report/model deliveries
are aborted on scope departure. Physical model admission is retained
until the subprocess exits.
