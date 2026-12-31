# Tempo Lean verification

Use `npm --prefix ui ci` once per checkout and again when its lockfile changes.
Run `tools/check.sh` for these short tests.

- Repertoire similarity tests the production ranking and position parser.
- The tactic worker and its engine protocol use Rust fixture tests. The
  separate tests requiring host Stockfish remain ignored by default.
- `npm --prefix ui test` runs JavaScript unit tests with Node's test runner.
  Add `*.test.js` cases under `ui` for changed behavior.

## Run a focused Rust test

Find the full name with `cargo test --locked --bin tempo -- --list`.
Run one case with `cargo test --locked --bin tempo -- <name> --exact`.

| Operation | Implementation | Test module |
| --- | --- | --- |
| Game scans and publication | [game_pipeline](../src/game_pipeline.rs) | [game_pipeline::tests](../src/game_pipeline/tests.rs) |
| Puzzle browsing and practice | [game_puzzles](../src/game_puzzles.rs) | [game_puzzles::tests](../src/game_puzzles/tests.rs) |
| Study card actions | [study_card_actions](../src/study_card_actions.rs) | [study_card_actions::tests](../src/study_card_actions/tests.rs) |
| Material qualification | [simplest](../src/capture_publication/simplest.rs) | [capture_publication::simplest::tests](../src/capture_publication/simplest/tests.rs) |
| Drill sessions | [drill](../src/drill.rs) | [drill::tests](../src/drill/tests.rs) |
| Opening gap edits | [gap_edit](../src/gap_edit.rs) | [gap_edit::tests](../src/gap_edit/tests.rs) |
| Coverage reports | [coverage](../src/coverage.rs) | [coverage::tests](../src/coverage/tests.rs) |
| Combined coverage | [combined](../src/coverage/combined.rs) | [coverage::combined::tests](../src/coverage/combined/tests.rs) |
| Coverage exclusions | [exclusion](../src/coverage/exclusion.rs) | [coverage::exclusion::tests](../src/coverage/exclusion/tests.rs) |
| Priority gaps | [priority](../src/coverage/priority.rs) | [coverage::priority::tests](../src/coverage/priority/tests.rs) |
| Coverage scans | [scan](../src/coverage/scan.rs) | [coverage::scan::tests](../src/coverage/scan/tests.rs) |
| Opening positions | [opening_browser](../src/opening_browser.rs) | [opening_browser::tests](../src/opening_browser/tests.rs) |
| Opening edits | [opening_edit](../src/opening_edit.rs) | [opening_edit::tests](../src/opening_edit_tests.rs) |
| Reply publication | [opening_reply_job](../src/opening_reply_job.rs) | [opening_reply_job::tests](../src/opening_reply_job/tests.rs) |
| Variation authoring | [variant_authoring](../src/variant_authoring.rs) | [variant_authoring::tests](../src/variant_authoring/tests.rs) |
| Opening passes | [opening_pass](../src/daily_store/opening_pass.rs) | [daily_store::opening_pass::tests](../src/daily_store/opening_pass/tests.rs) |
| Capture confirmation | [capture_recall](../src/capture_recall.rs) | [capture_recall::tests](../src/capture_recall/tests.rs) |
| Capture answer rechecks | [capture_answer_recheck](../src/capture_answer_recheck.rs) | [capture_publication::answer_recheck::tests](../src/capture_answer_recheck_tests.rs) |
| Pasted game departures | [paste_book](../src/paste_book.rs) | [paste_book::tests](../src/paste_book/tests.rs) |
| Threat sequences | [threat_analysis](../src/threat_analysis.rs) | [threat_analysis::tests](../src/threat_analysis/tests.rs) |
| Analysis requests | [http_analysis](../src/http_analysis.rs) | [http_analysis::tests](../src/http_analysis_tests.rs) |
| Job admission and recovery | [job_store](../src/job_store.rs) | [job_store::tests](../src/job_store_tests.rs) |
| Activity reports | [activity](../src/activity.rs) | [activity::tests](../src/activity/tests.rs) |

## Type and boundary checks

Use `tools/check.sh typecheck` for a locked Rust workspace type check. Before
merging, run `tools/check.sh boundary`. It starts with the full locked
`opening-study` package suite, including future package tests. The runner
requires `an_intermediate_target_is_assessed_and_advances_after_correction`
to execute and pass, so an empty run fails verification. It then requires
each named Rust case to execute and pass:

- Missed-tactic explanations run through [the operation contract](study-feedback.md#explain-a-missed-tactic).
  The guard checks dependencies in the proof, composition and UI modules.
  The named native cases cover eight motifs, a changed defense, SQL column
  authorization with 10,000 unrelated cards, a later miss on an alternative
  branch, replay and correction during saturation. The mounted
  `tactic-explanation.test.js` cases check disclosure, delayed delivery,
  exact command identity, review, stale frames and title independence.
  Repeat a lost Answer and lost Next separately. Preserve the original Study
  command sequence with a changed or missing title. Migrate a schema-108
  active legacy receipt and compare it byte for byte. Poison unused game
  markup and deny reads of its columns during the actual score projection.
  Inject a view that consults the forbidden column, require the read to fail
  and restore the original table before proving successful delivery again.
- Optional writes must yield to queued Study. Exercise Current, Next and
  Answer with competing optional work, including interrupted SQL, an exact
  Answer replay and a lost Next delivery. Check the shared 25 ms transaction
  limit, 10 ms archive limit, zero lock wait and ordinary policy restoration.
  Delay the actual Priority Gaps head update and require rollback on expiry
  or shutdown. A stale basis must leave the previous generation available.
  Verify interrupted nightly reads and writes allow a same-day retry after physical completion.
  Hold the shared blocking pool busy and require both Coverage preparations
  to release their permits and drain while the pool remains saturated.
  Exercise the real scheduler from its readiness check through shutdown.
- Daily preparation reads Queue readiness and priority facts without calling the
  selector. The day worker expires at most 18 due tactic holds per writer turn.
  Including trigger effects, each turn changes at most 128 rows. The test measures
  the writer connection’s total changes for retained waiting captures with missing
  reservations under both trigger registration orders. A changed batch restores
  reservations and candidates, invalidates the current order and advances the
  personal tactics revision once. Future, permanent and authoritative holds remain
  unchanged. An injected revision failure must roll back the entire batch for retry.
- Schema 112 changes the unhold trigger. An active captured card with an
  outstanding confirmation and no issued work must regain its reservation
  on expiry even if it became ready during the hold. Learning owns readiness.
  A future review date cannot hide that confirmation from Captured practice.
  Verify the upgrade preserves existing reservations and accepted history.
  If the old trigger already cleared a dated hold and left an outstanding
  future-due capture without pending or issued work, the stopped upgrade
  must report ambiguity and roll back. Hold history alone cannot tell us
  whether the learner later abandoned an offer.
- SQLite Answer returns the same receipt after replay and reopen with zero writes.
- HTTP owns registration and rejection rendering. Application operations
  consume decoded inputs, passive result types and bounded delivery directly.
  The upload test exercises malformed JSON through the mounted router and
  checks the import direction. The rebuild test checks that a successful
  count and a stale status both carry `Cache-Control: no-store`.
- HTTP hands the admitted book, anchor or conflict request to the bound
  Store reader. The mounted browsing case checks per-route capacity,
  dataset isolation, unchanged database version and callback ownership.
  Store binds correction commands to the Study or foreground lane.
  The boundary runner also checks the production server without the
  test harness’s root Database alias.
- Drill registers against its own service. Position ranking gets a database
  path and a separate permit. Both extractors return typed errors for HTTP
  rendering. The ingress test checks the registered state and rejection
  types, then stalls ranking while a recall command runs.
- Queue planning and selection cannot read Study state.
- Answer stays bounded with 10,000 unpublished Queue slots.
- Pending Next and Reveal (Again) use bounded SQLite work with 100,000
  unrelated quarantined Catalog rows. Changing the prepared priority changes
  the selected card.
- Current remains available without optional Catalog name reads.
- Opening issuance and recovery use the correct repertoire at a shared position.
- An interrupted opening returns at its missed move after three distinct accepted
  cards. The live Study command path preserves prior acceptance across cutover,
  rejects a withdrawn exact prelude despite a current transposed reply, and
  issues the retry even when an unscheduled suffix has malformed answers.
- A prepared opening remains issuable and gradable with oversized or unreadable legacy
  card titles. Replay preserves the accepted receipt after reopening the database.
- The real private router admits the owner to shared browser operations and
  denies invalid admission and host-only opening-miss operations.
- Archive freshness and replay stay independent of Runner status and private acceptance facts.
  Fresh SQLite connections admit only each archive or replay projection's named
  reads, including the basis-only check. The same boundary command mounts the
  real Games page in a local DOM fixture to check archive requests and rendering
  during Runner progress and malformed or unavailable status. It uses the locked
  UI dev dependencies and runs without launching a browser.
- The read-only Capture audit verifies retained repair receipts against the
  addressed original and corrected content.
- Authored Capture commits and replays its exact receipt during a held
  browser engine request. The threat route verifies legal turns, exact move
  notation, successive played positions, absolute advantage threshold, and
  bounded failure without a readable profile database. Socket-independent
  sequence tests exercise the exact Chess positions, check, cap and partial
  failure. Mounted tests cover the shared board shortcut, Games replay,
  numbered arrows, evaluation differences, orientation, width, and cancelled
  results. Held and failed ordinary engine deliveries and Coverage gap reviews
  cannot suppress or restart an explicit threat. Routed tests hold automatic
  Stockfish analysis through cancellation and require acknowledgement before
  dispatching the threat. They verify one visible resume and strictly deeper
  scores. Worker tests verify engine cleanup before acknowledging its slot.
  The mounted WorkspaceBoard,
  Similar Moves, Games replay and Coverage cases exercise those independent
  requests and relevant position changes.
- Coverage forecast fixtures run with the locked chess-only Python tools project.
  Use `uv run --project tools/python --locked --no-dev python -B tools/test_coverage.py`
  to run them directly. They check ownership of shared and variant gaps with
  deterministic opponent replies. They require neither Maia weights nor a
  running worker.
- Shutdown reports a claimed commit failure after its caller disconnects.

Use `cargo test --locked --bin tempo NAME -- --exact` for another addressed
case. Check the output for an executed test. Run the affected domain,
storage or HTTP tests when these checks do not cover the diff.

Build changed UI with `npm --prefix ui run build`. Layout and interaction
can be checked manually on a disposable profile. Automated checking does
not install or launch a browser. For a mounted Study check, use two
repertoires sharing a position on disposable data and confirm that the issued
repertoire is visible before move input is enabled.

The script reports elapsed time per check. Cargo reports compilation separately.
Reuse the same target directory for repeated checks and run dependency setup
only when needed. Record the revision and distinguish warm runs from compilation
and provisioning.

Managed qualification verifies the sealed package, rehearses a
migration from the currently installed database, compares retained data
and confirms clean stop. Archived replay suites are retired.

For active Study, keep all 64 squares and the inset rank and file labels
visible together. On phones the board sits below the app header and the
Study controls and feedback scroll independently. Verify in portrait and short
landscape that counts, notices, Add more and transitions between opening and
tactic cards leave the board in place. Check that rotation and keyboard entry
still fit the whole board. In Settings, toggle Dark mode and reload both
browser entry points to check that each origin keeps its saved preference.

### Study while an archive scan runs

On a disposable retained database, compare the same Study commands with the
archive idle, advancing and failing. Sample request wait and handling
separately from SQLite commit. Verify that the existing activity and accepted
receipts survive and that a repeat command adds no effects. Sample the
prepared order generation across unchanged idle periods and verify that a
real eligibility change still triggers publication.

Admitted Study Next, Answer, opening-line and puzzle-move commands take
priority in arrival order within Study. An active transaction finishes before
a new turn starts. Study retains two waiting admissions and the two-second
claim deadline. After four consecutive Study dispatches, a waiting general
proposal gets a turn. These turns alternate between general foreground and
background queues while both are waiting. Required preparation, including
startup seeding and prepared-order publication, retains its reserved
admission and shares arrival order with other background proposals. The
existing general-lane rotation applies when Study is empty. The SQLite Study
Next check holds the active writer, queues unrelated work first, and verifies
that both unrelated turns see the lease already committed. The writer check
keeps Study replenished and verifies the order of committed foreground,
background and required work while Study remains queued.

The read executors retain at most one read-only connection per existing
physical worker for application context, Current Study, Study counts and the
opening correction count. Each query gets its own transaction and work limits.
Queue preparation retains an idle connection for short probes. The correction
lane wakes on coalesced hints after writer turns exit their transactions.
Inserts into opening priority and updates to the daily clock supply hints.
Only a changed authoring identity or a new indexed goal after the cursor
can start capture between 60-second deferred-proof and cleanup sweeps.

Games Runner starts at most one archive or comparison turn per 100 ms cooldown. Other
eligible Games work can claim during that interval. The background scan
intake, detector publication, comparison feeder, comparison report apply, and payload reclamation yield to foreground
commands and required Queue publication through the optional writer slot.
Admission into that slot is limited to 15 ms and the transaction receives a
10 ms pre-commit budget. Detector apply takes at most four observations per turn. Comparison
report apply takes at most four decisions per turn. An expired apply leaves the last committed checkpoint available for
retry. Existing single-writer commit semantics preserve any accepted effects.

### Optional SQLite reader setup

Physical reader admission covers both connection setup and the query. The
request deadline and cancellation apply to schema resolution on fresh and
reused handles. Setup checks cancellation on each SQLite VM step and stops at
32,768 steps. Query execution receives the smaller of the operation's existing
allowance and the remainder of the two-million-step total after setup.
Diagnostics distinguish setup steps and sampled query steps. The opening
patterns regression keeps its 5,000-step query ceiling. A cold reader with an
oversized schema must fail before invoking its consumer. Delivery timeout
retains physical admission until the worker exits.

Personal tactic edits retain the earlier of the verification deadline and the
two-second setup cap. The required tactic edit setup test expires that deadline
or signals cancellation at the first SQLite VM step. Both must interrupt SQLite
before identity validation. The same invalid request without interruption must
reach identity validation and reject there, before PGN parsing.

### Provider inventory recovery

The provider adapter supplies the registered account keys, archive provenance
and whether an earlier window ordinal survives rediscovery. Daily sync looks
up each registered account in lexical order. Retry checks one failed job and
reacquires output capacity before admission. Only an unfrozen predecessor
cursor with a nonzero ordinal and mutable inventory restarts its rejection
count. Saved windows and offsets remain authoritative on restart. The runner
persists the frozen inventory and checkpoints. Window spelling has no authority.
The boundary suite exercises both order contracts, both registered providers,
output reservation recovery and the source saved by archive acceptance.

### Concurrent Capture and Study Answer on schema 118

Capture remains independent of active Study. It replays a known receipt
before publishing the addressed tactic, binding its full solution and
admitting any new confirmation in the same transaction. It never inspects
the active exercise. The runner also keeps provider windows opaque through
retrieval. The adapter supplies the existing staging identity and normalizes
empty responses while preserving original bytes for checkpoint offsets.

For one selected tactic, the application binds the new attempt and opaque
work ticket. Learning checks that card's eligibility and records at most
one confirmation grant keyed by card and attempt. Issuance gives no practice
credit. Creating, restarting or deleting a recall revokes the old grant.
Queue order, source, reservation and display labels confer no authority.

An older single-answer review rebound to a full line retains grading,
correction, completion, exact lease settlement and receipt. It earns no
credit on the replacement publication. Even for unchanged full-line content,
an outstanding confirmation can be graded only by its granted attempt.
Without that grant, leave the schedule and spacing intact. Restore only a
missing reservation for an outstanding active marker. Existing pending work
wins. The receipt, grading and addressed effects commit or roll back together.

Stopped migration installs empty grants. Schema 116 lacks proof of which
confirmation an active review was issued for. Finish that attempt and
preserve its receipt, then require a newly issued visit for credit. Never
reconstruct authority from reservation history or rewrite past answers.

On schemas 116 through 118 the Store checks the installed comparison layout
without requiring its optional publication row. Replay both stopped commands
with the head missing and verify that pending answers and prior receipts
survive unchanged. Suppressing the initial head insert during the 114 or
115 upgrade must roll back the transaction. A damaged comparison layout
must fail before Capture installation and on subsequent verification.

Provider metadata is limited to 256 KiB per response. The adapter accepts at most
1,024 archive entries or generated month windows, coalesces repeated discovery
months and checks the turn deadline through expansion. Game downloads retain
their 32 MiB limit. Jobs admits at most 256 KiB of encoded checkpoint data before
writer submission. Store enforces that byte ceiling on save and recovery.
Existing window order and offsets remain authoritative. Oversized inventories
fail the turn without advancing, truncating or deleting the saved checkpoint.
Before opening any staged record, Jobs requires a frozen current window.
Store checks the attached, complete provider payload against its job and
the adapter's window digest by primary key. The claimed byte offset must
match the stored offset and lie within the file, including exact EOF.
Without an attachment both window counters must be zero before discovery,
download or completion. Each rejected record consumes at least one byte.
Jobs checks the completed count plus this window's rejections against
SQLite's signed integer limit before processing and before accepting another
rejection. The completed count comes from the addressed job for ordinary
windows. During a recount it comes from the frozen cursor, since completion
takes the maximum of the original and recounted totals. Store rechecks the
same bounded cursor, attachment, offset and counters for the running job in
each record, rotation and completion transaction. Parser rejections and
conflicting archived outcomes consume the same rejection allowance. A full
counter still admits valid new and duplicate games. A stale checkpoint rolls
back the record, import details and downstream admissions together. A terminal ordinal
permits completion only without an attachment. A mismatch leaves the payload,
offset, rejected count and Games archive untouched. Schema 82 migrated
sidecars lack independent window digests. Only a grandfathered attachment
with the migration's predecessor basis and an archived same-job byte count
uses the retained frozen cursor as its window authority. Later downloads
on that lease require the ordinary digest.

### Writer registration

Store reads one dataset row, samples the registered path, and checks the
opened main database before publishing the writer. Once per startup, it
requests a 4 KiB SQLite VFS mapping limit and a single byte at offset zero.
No byte is dereferenced. The Darwin probe reads one kernel region record.
The Linux probe reads at most 1 MiB of this process's mapping metadata.
The VFS reference and previous mapping limit must be restored before
publishing. The probe performs no data writes and opens no credentials.
When mapping identity is unavailable, the service keeps SQLite's moved-file
guard and leaves Explorer unavailable. A pathname sample alone never
authorizes a credential address.

The registration regression pairs a sample from a byte-identical database
copy with the original connection. This reproduces the observations from a
replacement followed by restoration during registration. It checks both
zero and nonzero mapping limits and exercises credential status on the
original, the substituted copy, and the restored original.

### Paste Review and Spar engine deadlines

The mounted Spar game test checks the command and optional review capabilities
extracted from its runtime. With both review slots occupied, play through
checkmate, retry each move and compare the response to the persisted receipt.
The game must advance exactly once per accepted move. Study effects remain
independent of Spar and its optional analysis.

Paste preview admits one 16 KiB request. Its four seconds include a one-second
body limit, indexed lookup, one cold preparation and retry, and encoding.
Only the departure and revision cross into the review job. Reopening performs
the disclosure-aware lookup again. Practice answers never enter job storage.

POST under `/api/games/review/` accepts start, pause, resume and clear with
a browser UUID, dataset, review UUID and immutable command UUID. A start
replaces only its named predecessor and rechecks the route and book basis.
Pause and resume name the previous command. Clear addresses the review
through any progress. Replay returns the current receipt without new effects.
A superseded command conflicts. The read-only status operation requires the
three address fields. Only an addressed absence retires the browser handle.
A foreign dataset or unrecognized response preserves unresolved commands.
Two command deliveries (512 KiB, five seconds) and four
status deliveries (2 KiB, one second body plus 750 ms read) can run. No ingress
queue. Each response contains at most one bounded review. Hidden pages stop
polling. A journal retains uncertain commands until reconciliation.

Schema 120 adds at most 32 browser slots per library, each with one 512 KiB
payload. The writer replaces one slot atomically. A clear erases its payload
and retains a short-lived receipt. Only successful stages extend the 24-hour
lifetime. The runner reclaims one expired slot or selects the oldest eligible
turn, then moves it to the back after one stage. An idle runner checks each
second. Optional reads and writes use the existing bounded executors.
No Games, Study or Learning writes. No engine work inside a transaction.

The worker reserves a separate physical engine for HistoryRoots. One search
runs at a time with one bounded connection handshake. Depth 12 and 20 retain
10 and 60 second deadlines including validation and IPC. Busy or missing
capacity defers that stage for 1, 2, 4, 8 then 15 seconds until available.
A failed calculation gets two attempts per stage with other turns first.
The first confirmed mistake stays provisional until earlier turns finish.
The runner checks cancellation each second and fences publication by review,
generation and expiry even if cancellation races completion. The worker
keeps its permit until physical cleanup. No browser request drives dispatch.

Run the required boundary suite with the worker isolation test. Run
`cargo test --locked -p tempo-stockfish-analysis --bin tempo-tactic-worker native_review_and_live_analysis_overlap -- --ignored`
with Stockfish installed for concurrent native searches.

## Blind reports and optional work

Run `tools/check.sh boundary` on the combined tree. Exercise an incomplete
body for each Spar report, evidence and review entry point and for the
opening miss preview and Patterns preparation routes. Reject a competing
request before receiving its body. Verify recovery after expiry, cancellation
and malformed input. Confirm a missing random cursor affects only the draw,
an unreadable Leave projection cannot unsettle the handoff, and unprocessed
pasted turns reveal no assessment. The scheduled report HTTP
test issues a root prompt, a deeper prompt and a root prompt with a later
archived departure. It checks direct and conditional delivery, saved miss
evidence, exact replay, unrelated filters, archive playback and restoration.
The mounted tests cover late replies, visibility changes and other tabs.
Spar compares both saved and newly computed results and checks that positions
beyond the compared prefix cannot suppress an unrelated result.

The same gate denies display columns during opening issuance and resumption,
denies successor maintenance during a tactic miss, delays optional commits,
rejects incomplete layout definitions, replays failed scan projections and
fails provider construction during local and remote Games work. Use disposable
predecessor databases. Keep the original failures and restored passes with
the exact candidate evidence.

### Visible report admission

Within one browser document, each operation below admits one physical
delivery through fetch and JSON decoding. Changing a period, page, route or
selection, leaving the screen and returning, or aborting the client wait
does not free that slot. The visible caller discards obsolete results and
coalesces refreshes. Other operations keep their own admission. An idle slot
retains no payload. The server independently enforces its worker limits.

| Area | Separate operations |
|---|---|
| Openings | Pattern totals, examples and preparation each have a slot. Consistency disclosure is shared with workspace observation. Manual and automatic consistency scans share a second slot. Browse uses one slot per dataset across prefixes. |
| Library | Each selected repertoire endpoint and the personal puzzle list use one slot across pages. Selected puzzle lookup is separate. Card detail, analysis, puzzle edit and removal preview use the full addressed query across screens. |
| Games | Opening review, feedback, Forks, Missed tactics, Better captures (including its context read) and Tactical opportunities each have a slot. Pasted comparison and repertoire response share one preview slot. Review status has its own slot. |
| Study and Practice | Card notes, tactic feedback, comparison practice view, play resume and demonstration each have a slot. Both collections and visible reauthorization share the play slot. Explanation reads share a slot per lesson kind. |
| Coverage | Priority first-page refresh, pagination after a save and the selected gap have separate slots. A held poll cannot block navigation after a confirmed save. A retry waits for the previous transport to settle. |
| Spar | Route, departure, review status, catalog and report each have a slot. |

Admission counts against the same client attempt deadline as delivery.
The default is one second. Spar route allows two seconds, Spar review and
report and consistency scans three seconds, pasted response and status six
seconds. Pasted comparison uses the remaining lookup budget. A status wait
can release the browser journal on cancellation. Journaled commands retain
their original acceptance and recovery rules.
