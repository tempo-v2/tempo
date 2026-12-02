# Tempo Lean verification contract

Tempo verifies changes locally. Use `tools/check.sh` for the Rust type check
and run the tests that exercise the affected paths before merging. Record the
PR head, live base, tested tree, commands and results. If the tree changes,
rerun the affected checks.
Before merging, run `tools/check.sh boundary`.
It exercises real SQLite Answer replay and Queue ownership. Also run the
specific consumer checks for the contract that changed.

Install the UI dependencies once with `npm --prefix ui ci` and repeat when
the lockfile changes. For UI changes, run `npm --prefix ui run build` and the
affected unit or mounted cases. Select one mounted journey with `--case`
where supported. For Rust changes, use the affected Cargo test filter and
include the domain and storage consumers whose contracts changed.

Managed package qualification verifies the source and sealed artifacts and
rehearses migration, startup and clean stop on a consistent copy of the
installed database and staged uploads. It records package and preservation
evidence. The commands below can be run separately for affected surfaces.

## Invariants and entry points

| Invariant | Executable check and entry point | Cadence and evidence |
| --- | --- | --- |
| Study Answer, Reveal, correction, Next, Leave, retained command and receipt recovery | Workspace tests exercise real review, opening sessions, SQLite writes and startup. `qualify_study_feedback.cjs --case …` mounts the production client with controlled HTTP faults. `qualify_opening_line.cjs --case …` uses the real server, browser journal and database. | Run the affected Study cases, including recovery when a command or receipt changes. |
| Fresh, retained, retry and migrated opening selections | `review::tests`, `queue_store::tests`, `opening_line::tests` exercise issue/adopt, same content across selection paths, retention and cutover. Real HTTP rollover and loss of the optional forecast worker in `qualify_study_order.py`. Schema-44 mode also migrates a predecessor-authored database and exercises accepted-lost and undelivered Answers. | Run the affected selection or rollover case when Study ordering or delivery changes. |
| Queue/Study forbidden reads and optional provider independence | Real SQLite authorizers and controlled negative probes in review, opening line, queue store and related consumers. `qualify_study_order.py` holds, fails, recovers and substitutes actual provider intake through Games while Study completes and replays an Answer. `qualify_book_miss.py` exercises addressed book commands. | Run the actual authorizer or provider-independence test when a dependency changes. |
| Immutable accepted receipts and exactly-once Learning | Workspace persistence tests cover exact replay, rollback and unauthorized writes. `qualify_study_assessment.py` sends real commands and reads back durable effects. `qualify_study_order.py` and `qualify_puzzle_repair.cjs` cross binaries. | Run the affected transaction and replay checks when acceptance or persistence changes. |
| Imported setup/solver, engine and preserved repairs | Workspace capture/import, Chess and migration tests. `qualify_tactic_import.cjs` uses packaged CLI, browser and native worker. `qualify_puzzle_repair.cjs` starts schema 37, mounts a retained journal, migrates, applies the repair and checks real receipts. Stockfish crate runs both normally ignored native tests. | Use Stockfish 19 for an affected native engine, Capture or import path. |
| Prepared ordering, rollover and intake | `qualify_study_order.py` drains the prepared order through HTTP and checks rollover with the forecast worker stopped. `qualify_study_intake.py` exercises real Add more, pause, Next, duplicate delivery and cutover hold. | Run the affected HTTP intake or ordering scenario. Use schema-28 mode for that retained edge. |
| Repertoire replacement, naming, browsing and publication | Workspace catalog, opening edit and publication tests. Mounted `qualify_opening_line.cjs` edit and library selectors, `qualify_gap_resolution.cjs` addressed picker/apply, and Games fork/opening review. Full Gaps and `qualify_repertoire_consistency.cjs` exercise native preview, replay and saves. | Run the affected mounted editor, Catalog, Gaps or Games path. |
| Database migration and predecessor preservation | Locked workspace migration and storage tests, schema-37/44 executable paths, and Planning’s rehearsal using a disposable snapshot of the currently installed database and its uploads. Repeated migration and exact retained readback before live stop. | The managed installed-snapshot rehearsal is required. Run an archived replay when that transition changes. |
| Worker shutdown and clean stop | Workspace runtime/writer/Games consumer tests and `qualify_study_order.py` holding a claimed seed across SIGTERM, followed by the forecast worker stop. Planning rehearsal starts candidate with `--no-worker` and requires clean server stop. Current browser fixtures require the exact server clean-stop line and exit zero. Legacy servers and native workers must be live at the requested signal and may finish with SIGTERM or zero. Every mode rejects a prior exit or panic. | Managed rehearsal requires clean server stop. Run the shutdown consumer when worker lifecycle changes. |
| Core, board animation, audio and browser behavior | `qualify_data_table.cjs` exercises the installed lockfile Core dependency. Full Study/Opening Chromium includes motion and negative controls. WebKit mounts the desktop board-controls case. Audio checks seven recordings, retry silence, replay and mute. | Use the affected mounted or installed Core consumer when changing layout, motion, audio or Core. |
| Supporting Python tools and managed preflight | Locked uv unit suites for Coverage, opening-miss tools, forecast and pack builder. Planning executes managed install, preflight and schema-37 tests. | Run the affected Python modules when tools or managed release code change. |

## Private-mobile verification

On a local test host where the fixed private listener port is free, run
`node tools/qualify_opening_line.cjs /path/to/candidate/bin/tempo` and record
the emitted `PASS private-mobile:` results. The managed host already runs
its private listener on that port. Use the mounted private-mobile feedback
cases and native private-router checks for the surfaces they exercise.

## Release and historical applicability

Use the managed command in the Planning Lean operation contract for the
sealed-package rehearsal. Browser sweeps, native Stockfish matrices and
archive replay harnesses run only when selected for the affected behavior.

The optional historical review can select schema-28 Add More, retained Gaps
or the old opening-editor transition. Each selected case verifies its
published predecessor and, where applicable, the stopped snapshot. The
schema-44 Answer and schema-37 puzzle-repair harnesses remain available as
individual checks. Run them when changing those retained replay paths.

A toolchain or dependency-download error establishes no test result for the
commands it blocked. An assertion or protocol failure after test startup
requires diagnosis of the product or fixture. Keep those dispositions
separate from successful and demonstrably inapplicable checks.
