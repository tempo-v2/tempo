# Tempo

Tempo is a local chess trainer. Games imports and replays games. Openings
stores authored lines. Tactics owns a standalone puzzle library. Study
reviews published opening and tactic cards using Good, Again, and FSRS.

## Operation contract

| Operation | Owner, inputs and effect |
| --- | --- |
| Import games | Games accepts public provider account or PGN plus learner identity. The same canonical game and learner side reuse an archive record. The worker saves each canonical game and queues its scan in the same transaction. Import completes after archive acceptance. |
| Repertoire feedback | Games compares each learner occurrence against one eligible repertoire snapshot and saves a complete report. A game import or explicit archive scan can feed the same work as an individual comparison. A reply edit makes an earlier report outdated and preserves its original expected moves. |
| Generated game tactics | The [standalone tactic worker](stockfish-analysis/README.md#generated-tactic-publication-worker) confirms the simplest missed material win within 30 CP at depth 14. Games shows the proved continuation. Study uses the unique-answer rule and the same-piece capture exception. See [generated game tactics](docs/generated-game-tactics.md). |
| Save opening | Openings validates legal routes and publishes one response card at each learner decision. The destination selects a repertoire. A matching reply reuses the card, and a different reply at the same position returns a conflict. Existing conflicts are quarantined. |
| Author a repertoire variant | Openings stores a base repertoire reference and bounded, legal replacement routes. A preview pins the base reply revision, authored line revision and variant revision. The writer saves a variant change and its receipt together. If an entered line rejoins a retained shared route, Preview shows that the variant saves the line up to that position and uses the base continuation afterward. A shared gap uses the ordinary base authoring command. |
| Scan variant coverage | Coverage forecasts from a starting line and learner-move horizon using the effective replies supplied by Openings. A base transposition can rejoin a retained authored route. Coverage stores report pages on the original basis and identifies the owner of each gap. Variant forecasts produce authored coverage. |
| Publish tactic | Tactics validates every move of the supplied PGN and publishes the solver position and accepted moves. Stable content identity makes imports and worker replay idempotent. |
| Review | Study issues one durable attempt with a fixed answer set for the published card. The first legal answer or reveal accepts one Good/Again, writes FSRS and the repeat placement atomically, and saves a replayable receipt. Next is a separate operation. Source details are read separately after acceptance. |

### Global review scheduling

Learning uses a single card-agnostic FSRS policy. The Settings page owns the
global target retention preference (whole percent, 70–99; new installations and
schema 108 use 97). The scheduler receives the rating, prior stability,
difficulty and last assessment time, acceptance time, and target retention.
It never receives card kind, source, queue origin or exercise metadata.
The first reviewed pack card uses that same scheduler; there is no random
first interval. Capture confirmation and addressed opening miss/Again work
remain separate practice obligations, not additional interval algorithms.
Queue consumes Learning-owned confirmation start identities, an authoritative
ready-before range, and addressed waiting facts. Store maintains an indexed
projection of outstanding confirmations with current active, unheld, matching
Queue reservations. Marker, reservation and availability changes refresh only
the addressed row, while inactive and held confirmation markers remain intact.
Captured selection probes the NULL start and mature sequence ranges by index;
only the latest three distinct completion identities can fail the addressed
waiting check inside the mature range. Therefore at most four mature candidate
checks are needed, irrespective of retained inactive, held or waiting work.
No Queue consumer reads the private confirmation table or reconstructs the
three-completion rule. Ordinary unreserved capture backlog entries cannot be
waiting confirmations. Holding a pending PGN-priority confirmation removes its
priority while retaining the owed reservation; release restores a missing
waiting reservation from an older held record. During stopped migration, any
active unheld waiting marker left without pending or issued work by the older
hold path receives its addressed ordinary recall reservation. Conflicting
reservation versions fail atomically rather than admitting invalid work.
The guarded tactic selector denies direct reads of the capture confirmation
table and spacing clock. The Due/Order worker consumes the capture confirmation
table only through the published waiting view. Opening retry preparation still
uses the shared, bounded completion facts through its owned interface.
Queue reservation restoration uses only Learning’s published outstanding
confirmation identity; Catalog cannot query that view or confirmation storage
directly. The exact Store trigger can re-reserve a reactivated capture.

Changing retention is an explicit admin command, not a Study query. The
writer checks the dataset and settings revision, returning HTTP 409 on a
conflicting save, recalculates due dates from
the saved stability and last assessment time, and commits only the changed
dates, preference and Queue's dirty due/order basis together. No assessment,
memory state, receipt, hold, or new-card allowance is rewritten. The due
snapshot gets a separate current-day schedule watermark; its frozen new-card
and availability watermark is unchanged. Old staged builds are fenced by
coverage. Active attempts retain their identity and can still accept.

The command has a 1 KiB HTTP input, ordinary two-second writer admission
deadline and a 750 ms SQLite/application budget before commit. Learning
scans its index in batches of at most 256 rows, retaining only one batch in
memory. Larger datasets are subject to the same elapsed budget. Exceeding
the bound rolls back rather than saving a partially applied target. Schema 108 performs the initial reschedule in a
stopped migration. The same Learning function calculates dates in either
path. A due date-only change does not advance an opening assessment revision.

Position IDs hash a canonical orthodox position with side to move,
castling rights and legal en passant. Games and the scanner share that
representation with Openings. A saved feedback report is addressed by game
and repertoire, with one decision per learner ply and the exact revision
that supplied its answers. Capture findings retain their own game and ply
identity.

In **Repertoire gaps**, choose a base and create a named linked variant. In
**Edit variant**, paste the alternate PGN and choose the first move to replace.
Preview shows both moves and offers an optional Stockfish comparison. Save,
select a starting line, and scan. When you fill a gap, Preview shows whether the
continuation will be shared through the base or saved only to the variant.
A saved replacement keeps its cut and variant continuations until you remove
it, even if the base later chooses the same move.

The previous runtime is available in repository history. The current
runtime and browser application are GPL-3.0-or-later. The original license
notice is retained in LICENSE. The vendored Core 0.2.6 artifact contains its
third-party notices.

## Run locally

With Rust and Node installed:

```sh
npm --prefix ui ci
npm --prefix ui run build
cargo build --locked
mkdir -p .local
target/debug/tempo serve .local/tempo.sqlite3
```

Open **http://127.0.0.1:41823**. Settings stores public player names. Games
can import an entire provider archive, resume a failed import, or scan all
stored games against the repertoire as it exists today. The service owns
one background worker with bounded network calls and short SQLite writes.
The worker accepts work after opening its reader and recovering jobs.
Local PGN imports, scans and staged provider records need no HTTP client.
The first remote request builds the client within its provider turn. A build
failure leaves that job at its saved checkpoint. Retry can build the client
again. Only successful construction is cached for the worker's lifetime.
`serve DATABASE PORT --no-worker` runs the same browser and Study paths
with no provider or scanner activity.

Open an archived game and choose a repertoire for your side to see
**Repertoire feedback**. Use **Compare game** to fill a missing report or
**Refresh comparison** after editing the repertoire. The percentage divides
matches by assessed learner moves. Unassessed moves are listed separately.
Use **First repertoire mismatch** or a decision's **View position** to
inspect the board immediately before the move. Feedback leaves Study
scheduling independent.

Each submitted Again places the card into the persisted queue at the
drawn offset, or at the end of a shorter queue. Subsequent Again results
insert their own cards into that same queue. A replay leaves the recorded
insertion untouched.

Study shows the submitted move after Good and the solution after Again.
After a brief pause, a newly accepted Good loads the next card. If that
load fails, Retry sends only Next. Returning to a saved answer shows its
result without advancing. Board sounds can be changed in Settings on
desktop and private web. Each browser origin saves its own sound preference.
Games imports all records in a PGN file and checkpoints batches on this device.
Openings offers **Load all games and variations** for collections with a shared
starting position. For a single puzzle, game review or continuation, select
the game number. Move editors read tags, moves and variations and omit comments.
Use the notes importer for annotated repertoire notes.

Use **Capture** in the header or beside **Puzzle library** to paste a
Chess.com puzzle PGN, a Lichess puzzle PGN, or a Lichess puzzle ID. A
successful save clears and refocuses the input. A recognized Chess.com
puzzle link defaults to applying the first move as setup. For a link-free
export, choose **Chess.com puzzle** in **Import options**. Uncheck
**First move is setup** if the PGN already starts on the solver’s turn.
Saved puzzles with a recognized URL offer a backlink. At the next tactic
order rebuild, unseen captures get first use of available new-tactic slots,
oldest capture first.

Opening reviews recall the introduced moves leading to the selected response
and stop after that response. Shared position-and-move context already covered
that day replays automatically; unintroduced prefix moves are shown ungraded.
A correct contextual recall leaves its schedule unchanged, while a qualifying
miss receives Again. Every opening selection uses this same study interface.

### Authored puzzle integrity

Run `tempo audit-authored-puzzles DATABASE [AFTER]` on a consistent, read-only
SQLite backup. Each page reads up to 16 authored IDs and returns the cursor
for the next page. The output includes the saved route, answers, publication,
retirement, provenance and retained repair mapping. Catalog validation replays the
whole route. Retained evidence and fresh comparisons are reported separately.
A fresh comparison evaluates the solver start only and leaves unclear
orientation or incomplete engine results unresolved. Use an isolated companion
and allow at most 1.5 seconds per record for quick comparisons. External
callers can cancel a page and resume from the last completed cursor.

### Daily Study queue

Tempo prepares today's due reviews and applies the daily targets for new
opening moves and tactics. Each target defaults to 20. In Settings, set either
target to a non-negative whole number and pause either kind independently.
Target changes apply to the next Study day. A saved pause takes effect on
uncommitted daily introductions. Review membership uses the first build's
cutoff. New catalog entries join the next day's candidate pool, and retained
attempts and repeats keep their place. For an opening chain, each move takes a
slot and a child can be issued after its required parents are introduced.
Explicit Lichess pack study remains available independently.

Normal Study offers ready retries and ready daily work first. While regular
work is unavailable, ready reviews precede ready introductions. When there is
no ready daily work, Study offers unlearned captured puzzles and then unlearned
game puzzles. Captured puzzles include Puzzle Rush and other manual captures.
Learned puzzles remain in the normal scheduled-review group.
The summary shows remaining daily introductions, scheduled reviews and repeats,
and separate captured-puzzle and game-puzzle counts. Quota-exempt Game opening
introductions stay available outside the daily new count. Confirmed counts for
the same dataset and day remain visible while incomplete totals update. Counts
and Study continuation have separate readiness.

Personalized new opening order prioritizes positions reached on your turn
in the first 15 moves of your standard-start games over the previous 450
completed days. Each game contributes once per position, even for a missed
reply. Weight halves every 14 days. Colours and repertoires compete together.
Prerequisites, explicit priorities and committed slots still apply. The daily
background calculation can publish independently of Maia. With no evidence,
the existing Maia or saved order applies, with Standard as the final fallback.

A separate process estimates opening encounters with the same provisioned
Maia runtime as Coverage. For a local checkout, run it alongside the serving
command:

```sh
target/debug/tempo daily-queue-worker .local/tempo.dq
```

The worker uses a private, versioned Unix socket in the `.dq` directory
next to the database. Run matching server and worker builds. If the worker is
stopped, the socket is unavailable, or Maia is busy, Tempo prepares the day
using the last complete opening order or Standard. A valid daily result can
reorder only uncommitted openings. Applying a Coverage report can still
reorder the remaining due reviews in its scope.

For a managed macOS release, render `com.tempo-v2.lean.daily-queue.plist` from
`tools/daily-queue-launch-agent.py` using the exact installed release binary and
retained database. Register it in the same user LaunchAgent domain as Tempo.
Keep that label separate from the serving and tactic worker jobs. Stop the old
worker before switching its release and verify both the running worker and the
Study fallback with the worker stopped. Schema-19 database migration begins
new allocations on the first local day after cutover.

While holding the database lock, startup invalidates the disposable saved order
with one Queue-owned row update. The existing day, allowances, active exercise,
leases, retries and Learning are retained; the worker rebuilds unissued work
using the current ordering policy. The server starts its SQLite writer before
attempting to start the Study queue preparation thread. A thread launch error
is logged and the HTTP server still starts. Health reads no database state and
context reads only the retained dataset identity. Study can resume an existing
activity and replay its accepted answers. New selection waits for a newly
published order: Next returns `study_preparing` while preparation is running,
or `study_preparation_unavailable` if its worker is unavailable. Restarting the
server retries the preparation thread launch.

## Verification

Install the locked UI dependencies once with `npm --prefix ui ci`. Run
`tools/check.sh` for the short local suite. It runs the repertoire command
tests, tactic worker and engine protocol tests, and JavaScript unit tests
through Node's test runner. Add JavaScript cases in `ui` as `*.test.js` files.
For a type check alone, use `tools/check.sh typecheck`.

Before merging, run `tools/check.sh boundary` and the targeted tests for
the changed behavior. See the [verification contract](docs/verification.md)
for test entry points. Managed package qualification rehearses the sealed
package against a consistent copy of the installed database. Browser
automation and archived replay suites are retired.

## Saving opening lines

**Add line** stages larger drafts in batches. A successful save makes the
branches available together. If a reply conflicts, review the proposed and
existing moves. Remove the unwanted branch or use the separate replacement
preview where offered. A failed Add line leaves the published replies intact.
Retry an interrupted save with its original request. A completed request
returns the original receipt. Study preparation can finish after the save.

The stopped-service `tempo import-content` command remains available for
existing opening and tactic JSON exports.

Openings → Gaps saves large continuations online in bounded batches. Tempo
validates the full PGN first. Each batch's content and checkpoint commit together.
Retry uses the original previewed command and resumes at the last checkpoint.
If another edit changes the repertoire between batches, Tempo reports the
committed progress and asks for a fresh scan. Older exported gap files can
still be imported with `tempo import-content DATABASE gap tempo-gap.json`
while Tempo is stopped.

A service backup that must resume queued PGN uploads includes the SQLite
database and its adjacent `.uploads` directory. Stop the service before
copying both for a coordinated release or rollback. Legacy opening import
requires exclusive database ownership.

## Recover opening moves missed outside Study

Use an explicit selection and preview when you want a game decision or a manual
observation to count as a miss. An introduced card receives the usual FSRS Again
at acceptance. An unseen card is prioritized with its required parents for
normal Study, within the existing opening allowance. A known card can also have
unseen parents. A receipt shows the accepted learning effect and links to the
goal that tracks later introduction progress.

The Python client uses the local HTTP service. Put one selection per line in
`selected.jsonl`, in the order you want to apply them. Use real card, game and
repertoire IDs. Give each new manual observation a stable UUID.

```jsonl
{"kind":"archived_game","game_id":"GAME_ID","repertoire_id":"REPERTOIRE_ID","plies":[6,12]}
{"kind":"manual","card_id":"CARD_ID","event_id":"3b523a2d-c06d-4cdd-8c44-c89df954759c"}
```

Archived selections use an already completed current comparison for that
repertoire. Omit `plies` to preview all differing positions in that explicitly
selected game and repertoire. Repeated differing plies at one position share
one event. Read the summary before applying it. Several distinct events can
apply Again to the same known card.

```sh
python3 tools/opening_miss.py --url http://127.0.0.1:41823 prepare selected.jsonl misses.jsonl
python3 tools/opening_miss.py --url http://127.0.0.1:41823 apply misses.jsonl
python3 tools/opening_miss.py --url http://127.0.0.1:41823 status --goal 42
python3 tools/opening_miss.py --url http://127.0.0.1:41823 cancel-priority 42
```

Resume an interrupted apply with the same manifest and its `.journal`. The
client resolves the exact pending operation before sending another. Prepare
definitively stale unresolved items in a new manifest from the same event
identities. Exit 0 means all items resolved successfully, 2 means some items
were rejected or require fresh preparation, 3 means delivery remains pending
or the batch stopped at a dataset or request conflict, and 1 means a client or
configuration failure. Cancellation withdraws future uncommitted priority.
Accepted grades and committed work remain in history.

If a backup restore can omit newer opening-miss receipts, stop old manifest
replays. Reconcile their results against the restored ledger before explicitly
preparing any unresolved observation again. A dataset match by itself cannot
establish that a restored copy still contains newer receipts.

The API uses the dataset returned by `GET /api/tactics/capture-context`.
Send one selection to `POST /api/openings/misses/preview` with `dataset`, a
UUID `request_id`, and `source`. Manual source uses `kind: manual`,
`event_id`, and top-level `card_id`. Archived source uses
`kind: archived_game`, `game_id`, `repertoire_id`, all sorted differing
`decision_plies` at the top-level `position_id`, and the current
`report_generation`, `comparator_version`, and `repertoire_revision`. Optional
bounded `provenance` is retained with the command. Submit the returned
`command` to `POST /api/openings/misses`. An accepted or previously
processed preview returns its receipt directly.

Poll `GET /api/openings/misses/receipts/{request_id}?dataset=DATASET` to verify
delivery, or `GET /api/openings/introduction-priorities/{goal_id}?dataset=DATASET`
for live status. A missing receipt can still be in flight. Retrying the exact
apply resolves uncertainty. To withdraw a goal, use
`POST /api/openings/introduction-priorities/{goal_id}/cancel` with
`{"dataset":"DATASET"}`. Archives and comparisons remain independent of apply.

## Archive conversion and recovery

With the service stopped, run `tempo migrate-games DATABASE` on the existing
Lean database before starting this release. The command acquires the service
lock and converts archived routes to the versioned packed format in one
transaction. The schema-18 migration also assigns a canonical identity to each
authored opening. Equivalent saved lines in the same repertoire become aliases
of one active line. Their original IDs, titles and routes remain stored.
Game IDs, staged uploads, Study receipts and Learning are preserved. Keep the
stopped database and adjacent `.uploads` directory together for recovery, with
the executable and UI that served that schema.

Reload active Study and Tactics tabs during cutover. Tempo imports surviving
predecessor pending commands into its browser journals. An accepted Study result
can be recovered independently of loading the next card.

## Provider turns and repertoire choices

A provider job freezes its window inventory, stages each nonempty download
(up to 32 MiB), and accepts at most one record per turn. The file reference,
byte offset, accepted game or rejected record, and ready order are durable.
Restart and Retry continue the staged window at its saved offset. The
account checkpoint advances after all windows finish. Every Games job turn
uses one 60-second deadline for new work and writer admission. Short recovery
and claim attempts use separate two-second admission budgets. A claimed write
resolves before another turn can use its result. The next bounded claim records
a failed turn together with claiming the next job. Local blocking filesystem
operations retain the worker until they physically return. Unfinished
older manual uploads with a prior rejection replay in bounded turns from
the staged file because their old cursor can point inside a rejected game.
Already accepted records are deduplicated. Completion uses the replay's
physical rejection count.

The Openings editor requests up to 50 destination choices by repertoire
identity and practice color. Each choice keeps the first authored line as
its display example. The picker follows the same indexed lookup through
migration and newly saved content. Choice paging has its own read slot and
the same SQL budget as other optional reads.

### Repertoire coverage

On the Apple silicon Tempo host, run `tools/setup-coverage.sh` with uv 0.13.4.
It synchronizes the locked Python 3.12.12 Maia-3 5M CPU environment and verifies
the weights checksum. Pass a disposable runtime directory as the first argument
to rehearse provisioning and synchronization away from the serving runtime. Scans use 1500/1500 Elo and include the available recent
move history. In Openings → Gaps, choose a repertoire, starting PGN and horizon.
The forecast follows your saved responses and branches on Maia's opponent move
probabilities. Authored coverage counts complete paths through your chosen move.
Personally studied coverage requires a completed review on each current response.
Both are conditional on the starting line. Early game endings are shown separately.
A scan expands up to 3,000 positions, most probable first. Unexplored probability
and conflicting replies contribute to the displayed uncertainty range.

Open a gap in Lichess, extend the line and paste its exported PGN in Tempo.
Preview shows the learner replies below the selected position, including legal
transpositions and variations. Save commits those lines together. Scanning and
previewing leave the repertoire and learning history untouched.

After a scan, **Apply to opening order** ranks reached opening cards by their
estimated chance of occurring. An older Maia-2 report can still be read and
its PGN edits retried. Rescan before applying its order. New cards use the saved
order when Settings →
New opening order is Personalized. Within an applied group, the due selector chooses the
highest-ranked eligible review when the next due opening belongs to that
group. The command preserves committed attempts, Again placement and FSRS due
times. Rank preparation runs outside the writer and activates in one commit
after bounded staging turns.

### Private web access

To use the full Tempo app from another device, provision the server
process with `TEMPO_LEAN_WEB_ORIGIN` (the exact Tailscale HTTPS origin with
a port, for example `https://your-mac.tailname.ts.net:10000`) and
`TEMPO_LEAN_WEB_TAILSCALE_LOGIN` (the owner's Serve login). Set both in
the managed server's launch environment. The server opens a separate
listener on `127.0.0.1:41824` with the same browser operations, dataset,
and writer as desktop. Host-only tools still use the local listener. A
configuration or binding failure is logged and disables that listener.

On the host, add the dedicated tailnet-only mapping with
`tailscale serve --bg --https=10000 http://127.0.0.1:41824` and confirm
the mapping with `tailscale serve status`. To remove this entry, use
`tailscale serve --https=10000 off`. The Mac and Lean service need to be
awake. Pending actions are recovered by the browser that sent them.

### Backfill opening misses from the archive

The backfill considers all current authored lines for the learner's side. It
uses the first learner departure and requires one exact active card. Ambiguous
departures and opponent departures produce no learning action.

```sh
python3 tools/opening_miss.py --url http://127.0.0.1:41823 backfill prepare
python3 tools/opening_miss.py --url http://127.0.0.1:41823 backfill apply RUN_UUID --enable-future
python3 tools/opening_miss.py --url http://127.0.0.1:41823 backfill status
```

Prepare freezes the archive through the current instant, covering today and
the 29 previous study-local dates. Games run in date order. Within a day,
date-only entries use archive order and known times then use chronological order.
Read the returned summary and use
`backfill status --after NEXT_AFTER` for subsequent pages. An authoring change
can require fresh preparation before apply. Reuse the same run UUID to resume
a started backfill. Exit 3 means preparation or application remains in progress.
Exit 2 signals a stale preview or deferred review items. Read status for details.

`--enable-future` uses the same saved preference as **Automatic opening-miss
recovery** in Settings. Future work starts after the frozen archive boundary
as games arrive through existing imports. Date-only arrivals on the
activation date are reported separately because their order relative to the
cutoff is unknown. Turning the setting off pauses future applications. Turning
it back on resumes from the same archive checkpoint. Existing grades and
receipts remain available.

### Shared data table

`TempoDataTable` in `ui/src/tempo_data_table.jsx` displays addressed rows already
available to its caller. Supply an accessible `label`, immutable `rows`, a stable
unique `rowKey(row)`, and `columns` keyed by unique string IDs. Each column
supplies a label, a pure cell renderer, and optionally an ascending comparator.
`columnOrder` lists the visible IDs from left to right. A null `sortBy` uses
source order. A sort object selects a visible sortable column and an ascending
or descending direction. Equal values retain source order. Header clicks request
a new sort via `onSortChange`. A caller can opt into mount-local sorting with
`sortable` and omit both controlled sort props. Other tables omit the callback
to display fixed order.
Invalid column, sort, or page-size configuration raises a programming error.

A positive integer `maxRows` caps each page. Changing sort or page size restarts
at page one. Empty input shows the column headers. The component sorts at most
the supplied rows and renders at most one page of cells. It performs zero
requests and durable writes. Page state lasts for the mount. Gap review supplies
at most one row per legal move and keeps selection, scoring and recommendation
attached to the accepted review when the user changes the display.


The archive, libraries, decision reports and authoring previews present rows
that their features already loaded. Table paging and sorting never load
further rows. Explicit source paging uses the original cursor and retry paths.
Row actions retain their original identities. Sorting does not change engine
recommendations, forecast order, selection, or pending command envelopes.
Gaps owns its report-page read independently of authoring command admission.
Similar Positions reads dataset identity through the application context.
