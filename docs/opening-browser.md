# Opening browser and manual analysis

Openings starts on a playable standard-position board with optional algebraic
move entry, even while the profile check is pending or unavailable. The browser
keeps the game and the working analysis line separately. After application
context verifies the dataset, an untouched board may restore the matching
session. Moves, resets, board options and in-progress notation entered during
the wait take precedence. Before verification, the browser reads and writes no
saved board state and makes no repertoire lookups. The visible cursor determines the route. Selecting a repertoire shows its
distinct saved next moves in SAN, with blue arrows for each origin and
destination. The same move handler accepts board play, SAN buttons and
keyboard notation. Transpositions share continuations within one repertoire.
Linked variants and other starting
positions remain available through their existing workflows.

## Read operations

The browser reads application context for dataset identity. The Openings
Catalog owns the addressed repertoire, published route membership, and exact
reply facts. The book query accepts the active dataset, up to 1,024 canonical
moves, and a repertoire address or a repertoire page cursor. It checks one
indexed page of up to 50 repertoire choices. Matching rows use an indexed
prefix range. For a selected repertoire, the position projection checks the
current publication's indexed moves, including terminal positions. Both
the position and move indexes begin with repertoire, color and generation.
Seek directly within the current generation and check line membership to
exclude any partial gap preparation. An unreserved archive removes that line's edges.
Gap saves, route edits and retained trims share at most 64 temporary line IDs per repertoire, color and
generation before staging edges or deferring a large archive. Reject excess
work before accepting a new command. Seek past all plies of a nonmember in
one step. After 120 seconds the existing publication worker checks membership
again, reclaiming up to 126 unpublished edges from the end per writer turn
and releasing the reservation. A resumed batch checks the remaining prefix.
An expired replacement with an incomplete index cannot publish.
A replacement stages retained and rewritten edges in groups of four before
the head switch. Reclaim up to 126 old references per cleanup transaction.
Exact prefix membership remains separate for Spar. Starting at
the first exact disagreement, test the entered edges up to the first
unsaved move, then check the last edge independently for deletion.
Suppress protected positions before sending arrows, alternatives or edit
actions. No line labels or line payloads are needed to play a move.
Schema 115 streams the existing standard-start catalog paths during a
stopped atomic migration. New route references are prepared at publication
and become visible only through current catalog membership.

## Study this line

Review and Learn new moves resolve a published route through the displayed
position, starting from move one. The disposable Drill position read uses
the selected dataset, repertoire, color, moves, catalog revision and mode.
A separate disposable permit covers ingestion and ranking. Each page
examines at most 16 public routes and 1,024 plies under the 250 ms and
two-million-step limits. Fence pagination on publication and disclosure.
Reject a protected prefix. A page checks up to 256 supporting identities and
8,192 protection probes. The server keeps the last seek key private even
when every scanned line is protected. The browser receives an opaque
continuation token bound to dataset, book, color, revision, selected moves,
mode, rotation bookmark and disclosure. Up to 128 checkpoints live in memory for
30 seconds. Expiry, eviction or restart requires a fresh selection.
Each explicit position Review creates a fresh Recall session. Retries of
that launch reuse the session, independent of any saved Library session.
Leaving the page releases the exact disposable session when its revision
is known. Unconfirmed stops expire under the normal Drill idle limit.
After a lost Start or a revision conflict, Stop can request only the cursor
from `POST /api/drill/stop-cursor`. Drill checks the session and any known
incarnation without loading exercise content, extending the session, or
opening SQLite. The existing command slot and 250 ms deadline cover the
1 KiB body and immediate lock attempts. Only the exact returned cursor
can stop the session. A missing or replaced incarnation is already gone.
Recall checks authorization again at start, on moves, Reveal, resume and
replay. On visibility loss the Drill client clears the board and feedback.
A late delivery can supply a cursor but cannot display the move. On return
the client resumes that session and incarnation after pending work settles.
A withheld answer clears the presentation until a successful retry.
A final opponent move is playback only. A line may end on a
protected board without exposing any response from that position.
Review can end on the last introduced move even when the saved line
continues. A nonterminal opponent move needs its next learned reply.
Learn uses existing focused introduction eligibility. Prefer the entered order, then compare opponent Maia
probabilities after the anchor in sequence. A missing cache entry contributes
zero and ties keep stable route order. Neither Games data nor model execution
is required. The browser keeps one read outstanding for at most 30 seconds
across pages. It stores the last selected exactness, score and line for
each of the 32 most recently used mode and position combinations in this
tab. Resume strictly after that rank, wrapping once only when exhausted.
The bookmark cannot authorize a move or establish eligibility.
Hiding the page cancels outstanding selection reads and preserves any already journaled start.
Only the resolved line enters existing exact Recall or focused Study.
Selection and rotation supply no practice evidence. Focus retains its
original request, day and revision across uncertain delivery.

Changing the draft destination uses a separate addressed anchor read that
needs only prefix membership and legal move order. A rejected save can request
a conflict witness. That operation walks the proposed authoring suffix,
checks indexed learner replies, and seeks by the first conflicting card in
published line membership. It verifies up to 64 candidate routes, each capped
at 16 KiB and the canonical move limit. A witness identifies a line, current
revision and exact replacement ply. Work limits or an unavailable witness
leave the rejected save and draft available for review.

Book, anchor and conflict each reserve one route slot before reading the
body. A second delivery on that route is refused immediately. They share
the interactive executor (four workers and eight waiting slots overall)
so slow uploads never hold a database worker. The 250 ms total deadline
includes body, worker wait, SQL and encoding. The limits are two million
SQLite steps and a 2 MiB serialized reply. Browser
request bodies are capped at 24 KiB for book pages and 16 KiB for anchors
and conflict queries. The browser coalesces book reads and applies a reply
only to its originating dataset, route, and repertoire. It refreshes on mount,
visibility return, Retry and Study notifications, and every five seconds
while visible. Discard obsolete pages immediately and wait for the previous
book fetch and JSON decoding to settle before delivering the latest request.
Store checks the dataset, asks Study for protected positions, and reads published
repertoire facts in one snapshot. A page cursor with a different disclosure
basis requires a fresh lookup. It does not need game import, PGN
interpretation, Learning, Queue, Stockfish, Maia or Lichess.

## Optional analysis

The visible analysis view reuses the Stockfish and similarity endpoints and
their existing independent limits. Similar moves are addressed by verified
dataset, repertoire and practice color. The read transaction checks the
dataset before reading any repertoire or authored replies. Scores use White's
perspective. Maia probabilities use
the existing verified 1500 profile and the configured recent history. Maia
owns its published distribution format and model admission. An absent saved
distribution may use one isolated process with immediate admission, the
existing shared physical model lock, an eight-second deadline, and a 16 KiB
response cap. The preview process reads model files and publishes no cache or
Tempo content. It retains its local slot through termination and reap.

Lichess rated games use one optional credential per dataset and canonical
database address, saved through Settings. A fresh, uncached status reports
whether a token is saved and carries an opaque identity for the active profile.
The adapter derives that identity
from the service instance serving the registered database and the addressed
database file identity. A service restart or database replacement invalidates it.
Save and Remove carry the observed identity. The adapter rejects stale commands
before touching credential storage. Settings retains the draft and requires a
status reload before a new write. The host reads the dataset identity from
the already-open registered database during service setup. SQLite verifies
the registration still addresses its open file between two guarded file
identity checks. A disagreement leaves Explorer unavailable. A mode-0600
credential file in the private reserved `.tempo-lichess-explorer` directory
beside the database is named from that dataset identity and the full
canonical database address. A restarted service retains the credential for
the same dataset at the same address after an atomic migration or restore.
A different dataset at that address starts without a credential. A running
adapter becomes unavailable if its registered database file is replaced.
A database inside that directory or a redirected, linked, or
foreign credential entry makes the adapter unavailable. Saving and removal
touch only an entry the adapter owns. The adapter sends up to 256 credential
bytes only to the fixed HTTPS Lichess endpoint. Rated requests require the
board's verified dataset and position. The adapter returns a dataset change
before admission, credential access or external dispatch when the verified
dataset differs from its registration. The rated adapter admits one
request, uses a five-second deadline and a 64 KiB response cap, validates
legal moves and counts, and observes rate-limit backoff. Masters uses the existing
independent anonymous browser adapter. Each shows the per-move sample size and
a White/draw/Black outcome bar for any positive count. Browser requests cancel on
position change, hide or unmount. An unavailable source leaves the other
sources, board and authoring controls available.

### Move arrows

In Analyze position, the opening browser can draw a configurable number of arrows for one
enabled source at a time. The selector starts at Stockfish and can be turned
off. Green shows the engine's ranking for the side to move. Blue favors
smaller repertoire distances. Purple favors higher Maia move probabilities.
Gold and red show Lichess rated and Masters game scores, respectively, using
wins plus half the draws divided by sample size for the side to move. The
move rows show the underlying game counts. Width indicates rank, and equally
scored moves receive equal widths. Promotions sharing a path use the
best-ranked arrow on that path.

The analysis workspace chooses arrows from the ready result for the current
position and legal moves; the shared Board renders them. The selected limit is
saved in this browser, defaults to three, and can be changed in Settings.
Hover or focus a move row to hide the other ranked move arrows. Other
overlays, such as threats, remain visible. The arrows and move rows use the
same position-scoped source results. Changing the arrow measure or flipping
the board makes no requests. A pending or unavailable result draws no arrows
for that measure. Returning to Browse removes the arrows and stops analysis reads.

## Authoring and recovery

### Delete from here

The last move is addressed by its preceding chess position and canonical
move. POST /api/openings/edit/branch-preview admits one independent reader
before the first body frame, with no wait, 16 KiB input, 2 MiB output,
two million SQLite steps and a ten-second total deadline. Preview checks the current repertoire revision, publication and
disclosure. It reports affected lines, archives, retired practice positions
and surviving shared positions. Cancel has no durable effect. Confirm sends
the preview basis and an immutable request through the shared edit journal.
Openings stages the affected repertoire under the existing reply publication
limits, rechecks its basis and commits the head switch and receipt together.
Keep the preceding prefix where it still contains a learner move. Archive
shorter lines and preserve shared replies and accepted history. Previous
single-route trim requests can still settle through the journal.
After acceptance, refresh the addressed dataset and return to the parent
only if still displaying the submitted route. A changed tab, position or
disclosure invalidates a preview without cancelling accepted work.

### Save a repertoire line

Every Library save, including a single line in a new repertoire, uses the
same addressed authoring command and browser recovery record as imported
branches. Retain the verified dataset, request ID, destination and exact
route before delivery. An unresolved earlier save keeps its place. Return
to the original profile for a dataset mismatch. Retry ambiguous delivery
with the same request. A valid receipt must identify the line and matching
repertoire and color before offering Study saved line. That shortcut passes
the request dataset and accepted IDs to the existing opening study chooser.
Saving alone neither starts a focus nor records practice.

### Save a continuation

Play or paste a continuation at the visible cursor. Save passes only that
route and its first uncovered learner decision to the existing authoring
preview. Explicit imported variations retain their shared lead-in.
A conflicting reply still requires a reviewed replacement.
An addressed draft from Browse, Games or
Opening Patterns carries its original dataset. The Library destination page
checks that dataset in the same read snapshot before looking up repertoires.
Saved-line navigation and retained rename refresh also check the dataset in
their own read snapshot before loading Catalog facts.
The save checks the draft dataset in the writer transaction before opening
publication. A conflicting learner reply uses the existing
revision-checked replacement command. Confirmation is fixed to the proposed
move. The browser retains the original continuation and exact replacement
request per dataset before delivery. Leaving the originating view cancels
its conflict preview. Leaving before delivery keeps a retained command
available for explicit resume. A replacement receipt must match the original
repertoire and practice color. Its outcome reaches the reopened form for
that command. The remaining line is a separate explicit save. Openings can
recover a retained in-flight draft after the original tab closes. Browse offers only
drafts for the dataset verified by application context. A session draft can
open Browse on reload. The Library editor opens after the user resumes a
matching draft. Session draft saves and cleanup affect only that dataset.
Pending commands resume with their original payload. Once the journal settles
the command, Browse resumes edits saved in that tab for the same dataset and
continuation, keeping the journal's replacement outcome.

In Games, **Add line from board position** and **Add line for [reply]** both
open a Library draft at the addressed game prefix. The former starts without a
destination. The latter preselects the reviewed repertoire and labels the
opening position with the uncovered reply. The Library uses the game origin,
draft position and verified dataset to offer Stockfish, including when the
draft has no reply label or repertoire selected. The equivalent gap draft from
Opening Patterns uses the same authoring path. Drafts for another profile and
drafts pending a Save have no Stockfish controls.

The Library owns the draft, and Stockfish supplies optional position evidence.
Opening a draft makes no engine request. Explicitly asking for scored moves or
previewing a continuation sends the current FEN to `POST /api/openings/engine-moves`.
Scored moves use one request with a 5.5-second client deadline. A continuation
issues one request at a time for at most 16 plies across eight full moves, with
a seven-second dispatch window and a twelve-second total client deadline. A
position with no legal moves offers no analysis. Busy or unavailable results
leave manual authoring available. Hiding the page or leaving the originating
draft cancels pending reads. Changing the draft position or losing the
verified profile removes its optional results. Preview writes no persistent
data. **Use this continuation** appends the preview to the draft only, and the
separate Save action publishes the selected line.

The shared **Move analysis** panel requests each available source while its
board is visible. Stockfish, Maia, and repertoire distances appear on the move
row. Rated and Masters each show a positive per-move game count alongside the
White/draw/Black outcome bar. The count includes the move’s share of all games
at the position when the source supplies validated position totals. Sources
with no results for the move take up no row space. Moving or leaving the board
cancels or fences the old result. Optional analysis never settles an edit.

Move analysis posts one current FEN with `move_analysis: true` and accepts `application/x-ndjson` from
`POST /api/openings/engine-moves`. The endpoint immediately admits at most one
body reader, caps that body at 2 KiB, and ends reception after one second.
It releases the receive slot when extraction ends. For ordinary JSON and
progressive requests alike, late body delivery, including malformed JSON,
returns unavailable and starts no work. Expired requests cannot displace a
scan, dispatch another engine request or deliver a buffered score. Timely
frames already delivered remain available to the board. The response streams newline-delimited JSON frames: complete, legal, distinct
sets of White-relative root scores at depths 8, 10, 12, 14, 16, 18 and 20
when completed by the same search. A cached depth-20 result may arrive as the
only frame. Unavailable results use a terminal status frame. The browser
checks the 64 KiB limit in bytes before parsing any frame.
The panel replaces the previous score set atomically, shows the current depth,
and retains the last completed set if the search ends early. Candidate rows rank
by Stockfish's side-to-move ordering on the known practice side's turn (Maia supplies
preliminary ordering until scores arrive) and Maia probability on the opponent's turn
(Stockfish breaks ties or supplies preliminary ordering). A selected repertoire
or a known line or gap color identifies the practice side. Without a known
practice side, Stockfish takes precedence. Unknown scores sort
after known scores for the primary metric. It uses the
existing owner-checked companion socket with a 1 KiB request, a 64 KiB cap per frame (at most seven frames), and immediate
admission to one optional analysis slot. The 90-second application deadline
includes receiving the body and socket exchange. The companion has a bounded
search with one Stockfish thread, 16 MiB hash, a 4 MiB engine output cap and
cancellation on socket closure. The physical slot stays occupied until the
engine exits. A busy, late or incomplete result leaves the other sources and
manual editing available. Any cache reuse is scoped to the exact Stockfish
search. The existing draft scored-move request still uses depth 8.
Explicit threats, scored moves, reply comparisons and move suggestions take
priority over automatic Move analysis. One explicit request reserves the slot
within its original deadline. It cancels an automatic search and waits for the
companion to acknowledge cleanup. A threat holds that reservation through all
of its comparisons. Additional explicit requests return Busy. The same
progressive delivery retains published scores and may restart once after the
explicit request, within its original deadline. It sends only deeper frames.
The position request has a 91-second client deadline and cancels on a change of
position, page hide or unmount.

The shared browser journal retains one exact add command per dataset, including
its resolved anchor, before delivery from Browse or Games. Commands carry the
dataset and a UUID through the ordinary authoring entry point. A competing
continuation cannot deliver while the first command is unresolved. Initial
delivery and retry both check the exact continuation and command under the
same per-dataset lock used for retention and settlement. The browser starts
the request inside that lock and releases it before waiting for the response.
If another tab has settled or replaced the command, the old editor makes no
request and directs the user to Browse for the currently retained draft. The Store
checks the exact versioned acceptance receipt before applying freshness or
Catalog effects and records it in the same
transaction as publication. One receipt write counts toward the existing
128-write limit. An accepted retry returns its original result even if
a later edit archived the line. A changed payload using the same UUID is
rejected. The browser requires the saved line and repertoire from the accepted
response before it clears the exact request. An incomplete response preserves
the frozen request for an explicit retry. After navigation or reload, Browse
offers the original draft for the verified dataset. A typed authoring rejection
releases that exact request so the user can correct the draft. In Browse and
Games, the resumed editor preserves same-tab corrections after rejection, and
the shared journal takes precedence for an unresolved request. A reopened form
drops its pending controls when its exact request settles. A result received after leaving
the form leaves the active view in place. Existing no-request callers continue
to use the existing line authoring contract.
