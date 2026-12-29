# Review similar positions

Openings owns this desktop review and the player’s confirmed edits. Under
Openings → Review similar positions, the player selects one repertoire and
practice color. The structural results are available independently of Stockfish.
A player can keep both replies for the current page or choose one legal saved
reply to preview on the other board, with or without engine evidence.

| Operation | Authority and effect | Bounds and failure |
| --- | --- | --- |
| Context and scan | Context returns only the active dataset. A scan captures the selected repertoire's current unambiguous authored replies and its reply and line revisions in a read transaction. Chess canonical position identity collapses transpositions. After the snapshot closes, compare distinct same-repertoire positions that have different saved replies. The distance weights each pawn bit difference by three, each other piece bit difference by one, and includes castling and legal en passant differences. Include distances through eight, nearest first, with canonical position identities breaking ties. Report the total and page by the last distance and canonical pair against the captured dataset, repertoire, practice color and both revisions. | At most 8,192 positions, 33,550,336 distinct board pairs and 24 pairs per response. Group by exact pawn structure and skip crossing groups when the pawn distance alone exceeds eight. One physical scan slot, immediate admission, a two-second deadline and eight million SQL steps. An oversized repertoire returns a work limit. An old page returns stale. Study supplies only blind positions for disclosure. No engine, Learning, Games or Coverage report inputs. |
| Saved routes | For one selected pair, resolve one current authored route per reply version. Return numbered SAN through the reply. A missing route leaves structural evidence visible and the response distinguishes a search limit. | One physical slot, immediate admission, the same two-second deadline and SQL budget, at most 2,000 selected-repertoire lines and 100,000 plies. Empty routes and search bounds are explicit. |
| Stockfish comparison | For a current pair on which both moves are legal, compare all legal first moves on each board in the same search frame. The engine companion returns the two authored replies, up to five plies per line, and the best legal root. Chess checks the variation and displays SAN. Use depth eight on both boards and scores relative to the repertoire side. Prefer a common reply only if it improves the other board by at least 50 centipawns and is within 30 centipawns of best on both boards. Gaining a forced win or escaping a forced loss counts as an improvement; a winning mate can match a winning-mate baseline. Keep mate distinct from centipawns. Both boards must finish at the same configured depth with matching engine identities. The addressed analysis rechecks the pair’s structural distance and revisions. | One pair in flight with immediate admission. An addressed read of two replies precedes at most two sequential companion requests within nine seconds. The shared companion owns process admission and cancellation, retains its physical slot through child cleanup, and inherits its five-second ceiling per position. An addressed freshness read also uses the original nine-second deadline. Busy, unavailable or incompatible evidence leaves structural results and editing available. |
| Preview and save | A preview addresses the captured pair and one of its current replies. Chess verifies legality on the other board. Openings uses the existing replacement planner for all affected authored routes, continuation trimming, reply retirement and transactional write budgets. Preview shows the before and after of each changed route. A preview is rejected if the position supplying the common reply loses its last authored route. Confirming sends the exact versioned preview identity; neither engine evidence nor a suggested ranking authorizes a write. | Preview and save preparation each have one read slot, immediate admission, a two-second deadline and an eight-million-step SQL budget. Use the replacement planner's bounded repertoires and actual 128-row online transaction limit. The foreground writer checks dataset, reply and line revisions and commits the changes and exact receipt atomically. Receipt lookup precedes freshness on replay. Archived lines and Study history remain recoverable. Stale or over-budget saves make no new changes. |

The routes are under `/api/openings/consistency`. Scan, offers, routes
and preview reserve their individual slots before reading the request body.
Their two-second clocks include receipt, validation, SQL and encoding.
Both comparison entry points share one slot from body receipt through
the final visibility check. Each search receives at most five seconds
of the original nine-second budget, including cache work and cleanup.
A stalled body cannot extend a deadline or admit another request on its slot.
 The mounted page reads
the repertoire picker and dataset context, then uses explicit scan, engine,
preview and save requests. Only the visible selected pair reads saved routes.
It can check eight pairs per click in sequence. Completed evidence may promote a
pair within the current page. Visibility or navigation cancels obsolete
disposable reads, including analysis when the player requests another results page. A visible report checks GET `/api/openings/consistency/disclosure` on Study
changes, return to visibility and five seconds after each read. One snapshot
supplies the dataset and the opaque disclosure basis used by the scan.
The read has one optional slot, no queue, a 250 ms deadline, two million
SQLite steps and a 2 MiB output limit. It never scans replies. Hide stale
rows, routes, previews and analysis during invalidation. A changed basis
requires a fresh filtered page. Retry a transient failure with bounded
backoff while visible. A stale address or a work limit requires user action.
Do not restart engines or resubmit saves. A saved revision supersedes old
results. A refusal for a historical lead-in conceals that route and its
dependent editor. Keep independently authorized rows and controls usable.
Route lookup and engine availability do not gate preview or save.
The browser journals a confirmed command per dataset before delivery and retries
the same command after a missing response, reload or navigation. Only that
command's matching receipt confirms it. Keeping both replies marks the pair
reviewed for the current page and writes nothing.

The review accepts JSON bodies up to 2 KiB. View serialization is limited to
2 MiB. It uses read-only connections with no SQLite lock wait. Save uses the
normal bounded Lean writer queue. No schema migration is required.

## Editing one saved line

In Openings → Library, Edit line opens the selected route as numbered notation.
The board follows the notation. Changing an existing learner reply at the
first differing move selects a repertoire-wide replacement. The notation and
board end at the replacement before Save. Save changes applies that replacement
to every route through the same canonical position in the selected repertoire.
Each affected route ends at the new reply. Study and Openings retain a reply
from a discarded continuation only if a surviving route still supports it.
Branch here creates a separate variation.

Openings owns `POST /api/openings/edit`. Both command kinds carry the dataset,
selected saved line and repertoire revision. A reply replacement also carries
the selected ply, new canonical move and a browser-generated request identity.
Other route edits send the proposed moves. The stored line supplies its name,
repertoire, practice color, initial position and continuation start. Chess
validates the move or route. The request limit is 16 KiB and the route limit is
1,024 plies. The server may report that a replacement is still publishing.

The browser journals the immutable command before sending it. The Library
scopes pending saves using application context. A temporarily unavailable
context retries once after 300 ms while the Library remains visible. A lost
initial delivery can retry the identical payload. After admission, the visible editor or Library
polls `GET /api/openings/edit/status` for that dataset and command. Each
delivery has a one-second deadline, and the next read waits one second.
Navigation or hiding the page aborts that read. A later visit resumes the
same status query. A missing command permits retry of the original payload.
Delivery to a different dataset leaves the original command pending. The
matching receipt or a conclusive rejection settles it. Openings reloads its
saved-line list after settlement. Showing a draft creates no practice evidence.

An ordinary route edit reuses the canonical ID of a matching archived route
and rejects a duplicate that is already active. Reply replacement publishes
each distinct resulting route once. The published label follows the selected
line. Original creation names and prior labels remain recoverable, including
for a repertoire root.
Gaps budgets reactivation of retained replies, including Queue projection
effects, when previewing a save and when choosing its next batch prefix.
When a removed reply loses its last authored line it leaves the current
repertoire even if the version was quarantined. The historical hold and
Learning remain recorded. An ordinary add or import rejects a held version.
An explicit reply replacement can reauthorize that exact historical version
and retains the prior hold and Learning records as history.

## Correcting a repertoire move from Study

Study offers **Edit** for the scheduled opening reply. During blind recall,
explicit confirmation ends the exercise without grading unanswered moves.
Openings resolves the exact published reply and incarnation against the active
dataset and opens the existing editor on the board before that move. The lookup uses
`GET /api/openings/edit`, one read slot with immediate admission, a 250 ms
deadline, two million SQL steps, indexed line references and one saved route
of at most 1,024 plies. A shared reply opens at the same canonical position.
Missing or stale content leaves the editor unavailable. The lookup reads
authored content and its revision. It starts when the editor opens. Leaving
the editor cancels the disposable read. Temporary view unavailability retries
once after 300 ms.

Save uses the same reply replacement and recovery journal as the Library.
For the replaced reply at the same canonical position, Learning
checks the retired version's outstanding accepted miss independently of
whether Queue already issued its retry. A miss resets the schedules for both
versions and retires the old miss. Queue admits the correction with normal
repeat spacing. An already queued or issued unmissed position transfers
without a reset or repeat delay. Both cases use the edit receipt as authority
for ungraded work. The route, Learning and Queue effects commit with that
receipt. The old assessment and route remain historical, unaffected replies
keep their progress, and replay does not draw again. A removed position with
no replacement creates no new work. The receipt reports how many missed
positions were reset and requeued.

After the save is confirmed, Study resumes in the addressed dataset. If Current
reports a changed exercise, Study closes that revision through the existing
journaled Leave operation and takes the normal Next path. A usable current
exercise resumes as usual. A corrected position can come back immediately
when no other prepared work is ready. If Current or context identifies a
different active dataset, Study keeps the save confirmed and stops its
automatic return before adopting an exercise or issuing work in that dataset.
The Study tab opens the active dataset on request. Cancel returns to Study.
An exercise that was already disclosed can resume if it is still current.

**Study → Marked cards → Delete** previews the affected saved lines. Each line
ends before the first occurrence of the reply. A line with no practiceable
prefix is archived. Shared prefixes and unrelated lines remain available.
Confirmation binds the preview to the exact reply incarnation, line and reply
revisions, and active generation. The existing staged publication worker
publishes all affected lines and replies together. The accepted receipt clears
the mark for the removed card. Archive, Learning history and accepted Study
receipts remain addressable. Preview uses its own optional read slot and the
same addressed route and context limits as reply replacement. Publishing
inherits the existing 120-second deadline and 128-row transaction limit.
