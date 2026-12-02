# Tempo

Tempo is a local chess trainer. Games imports and replays games. Openings
stores authored lines. Tactics owns a standalone puzzle library. Study
reviews published opening and tactic cards using Good, Again, and FSRS.

## Operation contract

| Operation | Owner, inputs and effect |
| --- | --- |
| Import games | Games accepts public provider account or PGN plus learner identity. The same canonical game and learner side reuse an archive record. The worker saves each canonical game and queues its scan in the same transaction. Import completes after archive acceptance. |
| Repertoire feedback | Games compares each learner occurrence against one eligible repertoire snapshot and saves a complete report. A game import or explicit archive scan can feed the same work as an individual comparison. A reply edit makes an earlier report outdated and preserves its original expected moves. |
| Capture analysis | Missed-capture findings wait for the [standalone tactic worker](stockfish-analysis/README.md#generated-tactic-publication-worker). Tactics publishes a finding only when a proposed capture is the unique best move at depth 10, with every alternative outside the 30-centipawn window. |
| Save opening | Openings validates legal routes and publishes one response card at each learner decision. The destination selects a repertoire. A matching reply reuses the card, and a different reply at the same position returns a conflict. Existing conflicts are quarantined. |
| Publish tactic | Tactics validates every move of the supplied PGN and publishes the solver position and accepted moves. Stable content identity makes imports and worker replay idempotent. |
| Review | Study issues one durable attempt with a fixed answer set for the published card. The first legal answer or reveal accepts one Good/Again, writes FSRS and the repeat placement atomically, and saves a replayable receipt. Next is a separate operation. Source details are read separately after acceptance. |
| Import old openings | One-time offline command takes a consistent read-only snapshot. It verifies and copies current repertoire content and starts schedules fresh. The new runtime cannot open a legacy database. |

Position IDs hash a canonical orthodox position with side to move,
castling rights and legal en passant. Games and the scanner share that
representation with Openings. A saved feedback report is addressed by game
and repertoire, with one decision per learner ply and the exact revision
that supplied its answers. Capture findings retain their own game and ply
identity.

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
target/debug/tempo import-openings /path/to/old.sqlite3 .local/tempo.sqlite3
target/debug/tempo serve .local/tempo.sqlite3
```

Omit the import command to start with an empty library. The migration
prints reconciled routes and response counts per repertoire. Any
unreconciled repertoire rolls back the whole import. Repeating the
migration reuses existing lines and does not reset their new schedules.

Open **http://127.0.0.1:41823**. Settings stores public player names. Games
can import an entire provider archive, resume a failed import, or scan all
stored games against the repertoire as it exists today. The service owns
one background worker with bounded network calls and short SQLite writes.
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
Game, opening, and puzzle PGN uploads accept up to 64 MiB. Games parses archives one game at a time.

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
retirement, provenance and repair mapping. Catalog validation replays the
whole route. Retained evidence and fresh comparisons are reported separately.
A fresh comparison evaluates the solver start only and leaves unclear
orientation or incomplete engine results unresolved. Use an isolated companion
and allow at most 1.5 seconds per record for quick comparisons. External
callers can cancel a page and resume from the last completed cursor.

The separate `repair-captured-puzzles DATABASE dry-run-mate-reversal` command
produces an addressed manifest for the confirmed two-ply mate reversal.
The stopped-writer apply command accepts its exact dataset, schema,
publication, Learning and affected work preconditions. A single transaction
publishes the corrected solver start, retires the original, withdraws its
addressed active work and records the repair receipt. Historical grades and
original Learning remain attached to the original. A separately generated
manifest is needed when the schema or preconditions change.

### Daily Study queue

Tempo prepares today's due reviews and up to 20 new opening moves and 20 new
tactics. Settings owns both limits. Review membership uses the first build's
cutoff. New catalog entries join the next day's candidate pool, and retained
attempts and repeats keep their place. For an opening chain, each move takes a
slot and a child can be issued after its required parents are introduced.
Explicit Lichess pack study remains available independently.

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

## Verification

Run `tools/check.sh` from a checkout to run the locked Rust workspace tests
and build the production UI using the vendored Core package. The
[`ordinary` CI job](.github/workflows/checks.yml) uses Rust 1.98.1 and Node
26.12.0. It runs on ready PRs targeting `main` and cancels superseded runs
for each PR. Use the same checks locally during draft work.

CI also exercises focused mounted opening Study, Drill, Games opening review
and [Study and Tactics recovery](docs/study-feedback.md) cases. Its real-server
checks use disposable databases to verify book misses, external-assessment
separation, prepared-order rollover after the forecast worker exits, and
Study acceptance during a stalled Games provider.

### Targeted qualification

The [verification contract](docs/verification.md) defines routine CI, exact-package
qualification, required evidence and historical applicability.

For mounted Chromium qualification, install the locked harness and its browser.
On a new Linux host, add `-- --with-deps` to the browser install command if its
system libraries are missing. The harness also uses the `sqlite3` CLI.

```sh
npm --prefix tools ci
npm --prefix tools run browser:install
npm --prefix ui ci
npm --prefix ui run build
cargo build --locked --release --bin tempo
node tools/qualify_opening_line.cjs target/release/tempo
node tools/qualify_study_feedback.cjs
node tools/qualify_board_audio.cjs
python3 tools/qualify_study_assessment.py target/release/tempo
node tools/qualify_gap_resolution.cjs --candidate-only target/release/tempo
node tools/qualify_game_feedback.cjs target/release/tempo
```

For desktop board layout changes, also run the WebKit case.

```sh
node tools/node_modules/playwright-core/cli.js install webkit
node tools/qualify_study_feedback.cjs --browser-engine webkit --case desktop_openings_keep_board_controls_in_details
```

Each Tempo binary must have the matching built `ui/dist` in the checkout path
used to compile it. Set
`TEMPO_QUALIFY_CHROME` only to exercise an explicitly chosen Chrome binary.
For changes to engine-backed tactics, repertoire consistency, or Gaps, run
the relevant qualification with the native worker and a Stockfish binary.
Use Stockfish 19 for Gaps and follow the native protocol test instructions in
[Stockfish analysis](stockfish-analysis/README.md).

```sh
cargo build --locked --release -p tempo-stockfish-analysis --bin tempo-tactic-worker
stockfish_bin=/path/to/stockfish
node tools/qualify_tactic_import.cjs target/release/tempo target/release/tempo-tactic-worker "$stockfish_bin"
node tools/qualify_repertoire_consistency.cjs target/release/tempo target/release/tempo-tactic-worker "$stockfish_bin"
TEMPO_QUALIFY_STOCKFISH="$stockfish_bin" node tools/qualify_gap_resolution.cjs --candidate-only target/release/tempo
```

For Coverage, daily forecast, opening-miss tooling, and pack-builder changes,
run the relevant Python tests with uv 0.13.4 and locked Python 3.12.12.
The pack builder test also needs `zstd`.

```sh
uv run --project tools/python --python 3.12.12 --locked --exact python -m unittest discover -s tools -p 'test_*.py'
uv run --project tools/python --python 3.12.12 --locked --exact python -m unittest discover -s tools/lichess-packs
```

For changes to migration or retained-command recovery, build each predecessor
with its matching UI in a separate checkout. Use the schema-44 binary
(`b1151743d6079c637b731621a20d564414af8236`) for prepared-order Answer replay.
Use the schema-37 binary (`e73bbe52098e4c5fdd7d8d06a91b32fc47b4fe2e`)
for mounted Study and Capture repair recovery.

```sh
cargo build --locked --bin tempo
python3 tools/qualify_study_order.py target/debug/tempo /path/to/schema-44/target/debug/tempo
candidate_tests=$(cargo test --locked --bin tempo --no-run --message-format=json |
  jq -er 'select(.reason == "compiler-artifact" and .target.name == "tempo" and .profile.test and .executable != null) | .executable')
node tools/qualify_puzzle_repair.cjs /path/to/schema-37/target/debug/tempo target/debug/tempo "$candidate_tests"
```

The monolithic `qualify_answer_ir` harness and its predecessor wrapper are
retired. Their old opening-introduction controller, schema-18/19/20 tab and
journal interpreters, historical puzzle/pack modes, and direct deck/retry table
fixture mutations are not supported qualification paths. This also retires
that harness's combined browser matrix for title invariance, competing tabs,
and Games/Openings browsing; it is not claimed as current passing coverage.
Current ordinary and full-line tactic grading/receipts remain covered by Rust
checks, while shared feedback, reload/retry behavior and audio are checked by
the focused production-client harnesses above.

Pass the predecessor and snapshot to exercise migration, sealed comparison
recovery, and a retained imported game in the Games screen.

```sh
node tools/qualify_game_feedback.cjs /path/to/candidate/tempo /path/to/predecessor/tempo \
  /path/to/predecessor-snapshot.sqlite3
```

Keep the schema-18
`tools/qualify_opening_batch_upgrade.py` migration check with its schema-17
predecessor and the `tools/qualify_game_ir.py` checks with their schema-8
candidate.

## Offline large content saves

If the browser reports that an opening save exceeds its row budget, stop the
service and run `tempo import-content DATABASE opening INPUT.json` with the same
opening save payload (name, color, route and destination). The `tactic` form
takes the same PGN and name input as the browser. These commands hold the
service's database lock and use the same atomic validation and conflict checks.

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
New openings uses Maia. Within an applied group, the due selector chooses the
highest-ranked eligible review when the next due opening belongs to that
group. The command preserves committed attempts, Again placement and FSRS due
times. Rank preparation runs outside the writer and activates in one commit
after bounded staging turns.

### Repertoire move similarity

Export one repertoire's active replies with
`tempo repertoire-similarity-input DATABASE REPERTOIRE COLOR`.
Pass that JSON as `repertoire` in a request with the complete position `fen`
to `tempo repertoire-similarity` on stdin. Optional `options.count` accepts
1–10 and defaults to 5. The reply gives the closest saved example for each
distinct legal move, using the repertoire's practice side. Distance compares
piece placement, castling rights and legally available en passant. Zero
distance means the same chess position. A ranked result can be empty.
Terminal and opponent-turn results have their own statuses. Errors are JSON
and exit nonzero. These commands leave the repertoire and Study data untouched.

### Private web access

To use Study, Tactics and Capture from another device, provision the server
process with `TEMPO_LEAN_WEB_ORIGIN` (the exact Tailscale HTTPS origin with
a port, for example `https://your-mac.tailname.ts.net:10000`) and
`TEMPO_LEAN_WEB_TAILSCALE_LOGIN` (the owner's Serve login). Set both in
the managed server's launch environment. The server opens a separate
listener on `127.0.0.1:41824` with the same dataset and writer. A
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
