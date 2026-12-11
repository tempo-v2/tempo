# Opening analysis

Openings Browse, saved-line replay, game replay and the opening editor use the same board timeline and sources. The user can step through a published route, try moves in memory and return to the original route. Only the owning editor can stage or save a reply. Study supplies the authorized published card address and handles return after a save. Analysis receives an authorized route and never supplies a Study move, assessment or Queue input.

Arrow keys step through the move list and a read-only replay board. Shift with either arrow steps through an interactive board, where the unmodified arrows still move the keyboard focus between squares. A board with no disclosed timeline does not register a replay action.

## Position evidence and comparison

The active board provides its canonical FEN and exact root and move prefix. Stockfish, Maia, repertoire similarity, rated Explorer and Masters have independent visible reads. Results use the applicable FEN, root and prefix, dataset and repertoire. Changing position aborts obsolete delivery and coalesces seeks for 110 ms before fetching. Hidden sources stop polling or requesting. Each source uses its existing server admission and deadline. Engine variations request two distinct legal roots through the same Stockfish companion, with its single physical slot and five-second deadline.

Opening comparison begins with the current repertoire. The comparison selector pages same-color repertoires using the current dataset. The explicit nearby request reads only one selected repertoire's published position snapshot. It uses the existing two-million-step SQL limit, 250 ms deadline, zero admission wait, one physical reader and 16,384-reply cap. It returns up to ten distinct positions ranked by the existing distance threshold and resolves only those positions and the current reply to published card versions. The lookup and its published reply addresses share one read transaction. An alternate repertoire uses a separate addressed lookup for the original published reply. Empty results and unavailable evidence leave the draft available.

Stockfish comparison consumes exactly two versioned published card addresses in one dataset. Application composition obtains the positions still withheld in active Study and filters nearby evidence before ranking. It reads guard facts and both published reply versions before pair analysis and rechecks them before returning. Comparison uses the existing pair slot, nine-second whole-operation deadline and worker budget. Catalog and the Stockfish adapter receive authorized facts without reading Study state. The editor and the saved-line disclosure each call the guarded authoring lookup using the returned address. Similar positions remain separate from each other's saved content.

## Linked variant editing

Variant previews obtain the current Study disclosure facts in the same
snapshot as their addressed Catalog and Coverage facts. They withhold a
protected base or variant reply before comparing a proposed move. The saved
replacement list discloses the route through each permitted alternate only.
An engine comparison rechecks the profile, variant basis and addressed
positions before returning notation or evaluation under one operation
deadline. Fresh saves recheck the prepared protected-position addresses in
the short writer transaction. An exact accepted or discarded command
recovers its receipt before this recheck.

## Edit and return

A staged replacement carries the existing dataset, line ID and revision, ply, legal UCI and immutable request. Preview runs the same read-only bounded planner used for replacement and verifies the current disclosure rule before delivering the affected routes. It shares the optional removal-preview slot, with a two-second deadline, eight-million-step SQL cap, 2 KiB request limit and existing 2 MiB output cap. A blind exercise can be closed only by the existing identity-bound authorization command. Save binds the preview to the exact request, published generation and reply revision, then publishes through the existing staged replacement writer and recovers through the exact journaled command and receipt.

A related edit can change the original draft's published revision. Keep the draft visible and disable saving against the stale revision. A replacement entering the job queue requires a preview basis. Previously admitted predecessor commands still resume through their original identities. A predecessor request that never reached admission requires a new preview. If the original visit closes, unsaved exploration is disposable. Accepted or uncertain saves keep their journal and normal recovery.

## Repertoire decisions from the board

Browse can enter analysis at an exact matching repertoire position. The saved
continuations shown there are indexed route facts. The Replace action at the
matched position prompts for a new legal move on the board or in the move table.
The editor still resolves
the canonical reply and asks for confirmation after the affected-line preview.
The conflict lookup receives withheld positions from application composition
in the same profile snapshot. It returns the same withheld result for any
proposal at a protected learner position. Its editing witness ends at the
addressed reply. Preview verifies disclosure for the addressed route before
comparing replies and for all affected routes before returning impact.

The Library authorizes one addressed saved-lines page against the active
Study disclosure facts in the same dataset snapshot. It refuses a page
containing a protected move and accepts a continuation cursor only if its
addressed line is still visible. Safe pages retain the 100-line limit and
the existing cursor. A refusal drops cached rows and can be retried from
the first page.

For a foreground Save, preparation records one canonical position identity
per submitted ply while interpreting the route, including lead-in moves.
The writer resolves an accepted exact receipt first. For a fresh request,
it intersects those positions with the withheld Study positions inside
the Save transaction before comparing Catalog replies or writing. A
protected Save leaves the active exercise and authored rows intact. Offline
import retains its separately locked entry point.

Direct line edits check the addressed saved route before comparing the
proposed continuation. The writer checks the old and proposed positions
again using the current Study disclosure facts before a fresh edit commits.
Exact accepted receipts resolve before either disclosure check.

After a replacement, the confirmed route can reopen the Browse workspace.
Normal Browse reads check the current repertoire for that exact route. Checking
coverage transfers the profile, repertoire address and visible board route to
Gaps. Gaps scans only after a separate user action and uses its existing
through-move input, request budget, report freshness and cancellation checks.
A current gap draft stays intact if it exists before dispatch or changes
during delivery. The Lichess action uses the same PGN export as Gaps.


Browse and positioned authoring share the active Study disclosure boundary.
Application reads the authoritative withheld positions after confirming the
profile, in the same read snapshot used to project published paths. Catalog
compares only the supplied legal tape through the first protected position.
Browse omits protected replies, examples whose routes cross that position,
and their cursor data. Paged results inspect at most one page plus one
candidate and resume at a public path boundary when skipping a protected
subtree. A cursor acquired before a new protected exercise is checked again
before reuse. Browser state retains the user's own moves while saved-example
playback is fetched again under current disclosure authority. The branch anchor returns an explicit withheld outcome for any
proposal played through the protected position.
