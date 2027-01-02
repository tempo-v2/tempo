# PGN import and Add line

## Commands and ownership

The browser owns file reading and draft selection. It examines successive 256 KiB
slices of a local Blob and records byte offsets, honoring quotes, comments and
variations. A new file, dataset change or unmount cancels the current read.
A single-entry screen asks for a game number before sending the selected moves.
No index lookup or status refresh accepts a command.

Games uses a player name, dataset and request per window. The browser targets
4 MiB at a record boundary and journals the source Blob and request IDs in
IndexedDB before delivery. Only a matching acceptance advances the cursor.
Restart retries the same ID. Earlier windows may already be accepted after
an interruption. A job receipt acknowledges intake. The Games worker separately
parses each game, archives canonical moves and reports accepted and rejected
counts. Capacity pressure keeps the current window retryable.

Openings bulk preview uses 256 KiB targets and collects distinct Chess routes
with their own starting positions. A continuation still requires the same
starting position and lead-in. A draft contains the main route, alternatives, side,
destination, start ply and name. Add line checks dataset, request fingerprint,
destination, Study disclosure and the learner reply at each position. A
conflict identifies the conflicting move and branch. No automatic replacement
is permitted. Removing a branch changes the draft for a new request.

## Publication and recovery

The HTTP adapter admits one durable opening save body at a time per router.
Variant preview, comparison, gap preview and correction each use their
existing read admission and deadline before receiving a body. A stalled
preview cannot occupy the save slot. The JSON window is 128 MiB plus 4096 bytes.
A collection can span windows. A normalized individual entry and the final opening draft
must fit a window. The retained opening command must also fit the browser’s
local storage quota before delivery. Two staging slots admit large opening saves. Save uses a
ten-second deadline including preparation. Browser cancellation does not
revoke an accepted command.

The application first checks for an existing receipt. A small plan can use
the existing short transaction. An estimate over budget rolls back before
staging. The staged operation addresses one repertoire and color. It copies
the current catalog into a hidden generation, adding routes and replies in
writer turns of at most 128 changes. The original head, line revision and
reply revision must remain current. Disclosure is rechecked on each turn.
Only the final transaction switches the head, records the request result,
invalidates the Daily projection and marks pending publication work durable.
An expired unpublished generation is disposable after 120 seconds without
a renewal. Retrying revalidates the original request.

The existing recovery worker drains up to twelve reply projections per turn,
with an epoch check to avoid activating superseded versions. Queue owns
activation. An interrupted save cannot remove a membership adopted by a
durable Gaps checkpoint. Cleanup prunes old catalog indexes in separate
transactions. The caller can recover an accepted result without waiting for
cleanup or an optional forecast.

Schema 128 upgrades stopped databases in a transaction. The upgrade preserves
game ordinals, in-flight upload chunks, correction steps, constraints, indexes
and triggers. It checks references before commit. Games keeps the old encoding
for short games and derives extended move counts from the complete payload.

## Qualification

Run `node tools/check-pgn-import.mjs target/debug/tempo` with Node, SQLite
and a locally built server. This uses an isolated temporary database. The
browser reader tests use dense records as well as long comments. The native
acceptance fixture uses annotated games so archive counts can be checked
without scheduling a million analysis jobs. Neither test qualifies a phone
or a live migration.

## Confirmed edits

Shared variant continuations and large Gaps replacements use the same hidden
catalog generation as Add line. The signed replacement supplies the exact
archived lines and retired cards. Only that confirmed set can be omitted.
The final transaction rechecks the originating draft, revision and disclosure,
then publishes with the originating operation's receipt. Recovery rechecks
that a retired card is still unpublished before clearing its projection.

Local variants stage the next epoch under a unique writer token. Readers
use the published epoch for lines, removals and indexed position references.
A superseding save invalidates the old token and reclaims unpublished work in
groups of 32 before staging its own delta. Line indexing and removal use up
to 96 addresses per writer turn. The final epoch and revision advance in
the receipt transaction. No variant operation issues a Study attempt.
