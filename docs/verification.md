# Tempo Lean verification contract

Tempo runs verification locally. Before merging, use `tools/check.sh` and
the targeted consumer checks for the exact integration tree. Record the PR
head, live base, tested tree, commands and results. A changed base or head
requires a refreshed integration tree and reruns of affected tests.

The managed release suite tests the sealed package from the exact published
main commit. It verifies the source tree, lockfiles, Core package, binaries
and entire UI asset inventory. It runs the locked Rust workspace suite and
staged consumer suites before activation.

## Invariants and entry points

| Invariant | Executable check and entry point | Cadence and evidence |
| --- | --- | --- |
| Study Answer, Reveal, correction, Next, Leave, retained command and receipt recovery | Workspace tests exercise real review, opening sessions, SQLite writes and startup. `qualify_study_feedback.cjs --case …` mounts the production client with controlled HTTP faults. `qualify_opening_line.cjs --case …` uses the real server, browser journal and database. | Run the affected cases locally before merge. Staged Chromium runs the complete feedback matrix and the local real-server opening surfaces. |
| Fresh, retained, retry and migrated opening selections | `review::tests`, `queue_store::tests`, `opening_line::tests` exercise issue/adopt, same content across selection paths, retention and cutover. Real HTTP rollover and loss of the optional forecast worker in `qualify_study_order.py`. Schema-44 mode also migrates a predecessor-authored database and exercises accepted-lost and undelivered Answers. | Local workspace and candidate-only order checks. Two binaries at staged release. The older HTTP Answer replay is distinct from mounted opening journal recovery. |
| Queue/Study forbidden reads and optional provider independence | Real SQLite authorizers and controlled negative probes in review, opening line, queue store and related consumers. `qualify_study_order.py` holds, fails, recovers and substitutes actual provider intake through Games while Study completes and replays an Answer. `qualify_book_miss.py` exercises addressed book commands. | Local workspace and staged checks include the negative probes. |
| Immutable accepted receipts and exactly-once Learning | Workspace persistence tests cover exact replay, rollback and unauthorized writes. `qualify_study_assessment.py` sends real commands and reads back durable effects. `qualify_study_order.py` and `qualify_puzzle_repair.cjs` cross binaries. | Local workspace and staged assessment. Staged historical replay for schema 44 and schema 37. |
| Imported setup/solver, engine and preserved repairs | Workspace capture/import, Chess and migration tests. `qualify_tactic_import.cjs` uses packaged CLI, browser and native worker. `qualify_puzzle_repair.cjs` starts schema 37, mounts a retained journal, migrates, applies the repair and checks real receipts. Stockfish crate runs both normally ignored native tests. | Local engine-free workspace checks. Staged release runs all native checks with Stockfish 19 and records its digest. |
| Prepared ordering, rollover and intake | `qualify_study_order.py` drains the prepared order through HTTP and checks rollover with the forecast worker stopped. `qualify_study_intake.py` exercises real Add more, pause, Next, duplicate delivery and cutover hold. | Staged candidate-only intake and schema-44 rollover. Schema-28 retained intake is an additional historical mode. |
| Repertoire replacement, naming, browsing and publication | Workspace catalog, opening edit and publication tests. Mounted `qualify_opening_line.cjs` edit and library selectors, `qualify_gap_resolution.cjs` addressed picker/apply, and Games fork/opening review. Full Gaps and `qualify_repertoire_consistency.cjs` exercise native preview, replay and saves. | Focused local checks. Staged opening, Gaps, Games review and native consistency. |
| Database migration and predecessor preservation | Locked workspace migration and storage tests, schema-37/44 executable paths, and Planning’s rehearsal using a disposable snapshot of the currently installed database and its uploads. Repeated migration and exact retained readback before live stop. | Local and staged workspace tests. Both historical binaries and installed-snapshot rehearsal at staged release. |
| Worker shutdown and clean stop | Workspace runtime/writer/Games consumer tests and `qualify_study_order.py` holding a claimed seed across SIGTERM, followed by the forecast worker stop. Planning rehearsal starts candidate with `--no-worker` and requires clean server stop. Current browser fixtures require the exact server clean-stop line and exit zero. Legacy servers and native workers must be live at the requested signal and may finish with SIGTERM or zero. Every mode rejects a prior exit or panic. | Local workspace and staged release. Tactic-worker SIGTERM exercises process stop. Graceful server drain has separate evidence. |
| Core, board animation, audio and browser behavior | `qualify_data_table.cjs` exercises the installed lockfile Core dependency. Full Study/Opening Chromium includes motion and negative controls. WebKit mounts the desktop board-controls case. Audio checks seven recordings, retry silence, replay and mute. | Staged tests run on the exact built UI. The host’s fixed live private listener requires a free-port local fixture host for the real-server private matrix. Physical device and audio-route acceptance is separate. |
| Supporting Python tools and managed preflight | Locked uv unit suites for Coverage, opening-miss tools, forecast and pack builder. Planning executes managed install, preflight and schema-37 tests. | Staged release. venv and package failures stop the suite before a receipt can be produced. |

Record the exact tested integration tree and successful local checks. The staged
release log is hashed and bound to the exact package, predecessor and Planning
gate scripts by the managed release procedure. Missing output, missing mandatory
dependencies, a failing assertion, unexpected fixture exit, timeout and
cancellation all leave the transfer without new passing evidence.

## Private-mobile verification

On a local test host where the fixed private listener port is free, run
`node tools/qualify_opening_line.cjs /path/to/candidate/bin/tempo` and record
the emitted `PASS private-mobile:` results. The managed host already runs
its private listener on that port. Its staged suite runs the real-server
opening cases on desktop and the local-mobile Library case. It also runs
the mounted private-mobile feedback fixtures and native private-router
boundary checks. These checks cover distinct surfaces.

## Release and historical applicability

The staged suites always run, including changes to their harnesses, shared
code, lockfiles or Core. There is no path classifier to silently omit a suite.
Use the managed command in the Planning Lean operation contract. To reproduce
the Tempo portion on a staged release directory:

```sh
bash tools/qualify_release.sh /path/to/schema44/bin/tempo /path/to/schema37/bin/tempo /path/to/stockfish
```

Install pinned Node 26.12.0, Rust 1.98.1, uv 0.13.4 with Python 3.12.12,
`jq`, `sqlite3`, `zstd`, and Stockfish 19. On Linux, provision Chromium and
WebKit system dependencies using the locked Playwright CLI before running.
The staged directory provides `bin/tempo`, `bin/tempo-tactic-worker`, and the
matching built UI. Qualification reinstalls the locked JavaScript test
dependencies and uses a fresh locked Python environment. The two retained release packages supply genuine binaries
and their matching built interfaces.

The schema-28 Add more snapshot mode, predecessor-only Games/Gaps modes,
and old opening-editor transition are selected when the release changes the
relevant retained protocol, historical interpretation or migration edge.
The managed qualification command requires a review record for every edge.
For an applicable edge it runs the named harness on the addressed predecessor
and compatible stopped snapshot, where needed. The receipt records positive
output, predecessor and snapshot digests. A demonstrably inapplicable edge
requires a reason. Unknown applicability or a missing fixture blocks qualification.
The schema-17 opening batch and schema-8 Games IR tools are historical pairs
for maintenance of those original transitions. The removed Answer IR program
has no live controller or qualification entry point. Its retired fixture
matrix provides no current evidence.

A toolchain or dependency-download error establishes no test result for the
commands it blocked. An assertion or protocol failure after test startup
requires diagnosis of the product or fixture. Keep those dispositions
separate from successful and demonstrably inapplicable checks.
