# Tempo Lean verification contract

`ordinary` is the required ready-PR check. Its checkout is GitHub's PR merge
commit. The job records its tree, PR head, and PR base. Before merging, require
a successful job for the final head and current `main` base. Update the PR
branch and rerun when main advances without a PR event. Draft conversion and
base retargeting supersede the previous PR run. Retargeting to main and making
a draft ready start the full job. Title/body edits use independent concurrency
and a distinct display name. Ignore skipped, cancelled, and unevaluated
dynamic-name entries. Only a completed `ordinary` job that ran the steps
provides evidence.

`merged-tree` runs on each push to main with separate concurrency per SHA.
It executes the real Rust Study review suite and the full mounted opening
matrix, including private mobile on the isolated runner. It checks that the
cutover receipt regression and private mobile cases ran. The coordinator checks its success on the exact
merged SHA. Managed qualification re-tests the staged
main package and verifies the commit, source tree, lockfiles, Core package,
two binaries and entire UI asset inventory before activation.

## Invariants and entry points

| Invariant | Executable check and entry point | Cadence and evidence |
| --- | --- | --- |
| Study Answer, Reveal, correction, Next, Leave, retained command and receipt recovery | Workspace tests exercise real review, opening sessions, SQLite writes and startup. `qualify_study_feedback.cjs --case …` mounts the production client with controlled HTTP faults. `qualify_opening_line.cjs --case …` uses the real server, browser journal and database. | Ordinary case list is in the workflow. Staged Chromium runs the complete feedback matrix and local opening surfaces. The complete opening matrix runs on main, including private mobile. |
| Fresh, retained, retry and migrated opening selections | `review::tests`, `queue_store::tests`, `opening_line::tests` exercise issue/adopt, same content across selection paths, retention and cutover. Real HTTP rollover and loss of the optional forecast worker in `qualify_study_order.py`. Schema-44 mode also migrates a predecessor-authored database and exercises accepted-lost and undelivered Answers. | Workspace and candidate-only order in ordinary. Two binaries at staged release. The older HTTP Answer replay is distinct from mounted opening journal recovery. |
| Queue/Study forbidden reads and optional provider independence | Real SQLite authorizers and controlled negative probes in review, opening line, queue store and related consumers. `qualify_study_order.py` holds, fails, recovers and substitutes actual provider intake through Games while Study completes and replays an Answer. `qualify_book_miss.py` exercises addressed book commands. | Ordinary. Keep the negative probes in the workspace run. |
| Immutable accepted receipts and exactly-once Learning | Workspace persistence tests cover exact replay, rollback and unauthorized writes. `qualify_study_assessment.py` sends real commands and reads back durable effects. `qualify_study_order.py` and `qualify_puzzle_repair.cjs` cross binaries. | Ordinary workspace and assessment. Staged historical replay for schema 44 and schema 37. |
| Imported setup/solver, engine and preserved repairs | Workspace capture/import, Chess and migration tests. `qualify_tactic_import.cjs` uses packaged CLI, browser and native worker. `qualify_puzzle_repair.cjs` starts schema 37, mounts a retained journal, migrates, applies the repair and checks real receipts. Stockfish crate runs both normally ignored native tests. | Ordinary engine-free checks. Staged release runs all native checks with Stockfish 19 and records its digest. |
| Prepared ordering, rollover and intake | `qualify_study_order.py` drains the prepared order through HTTP and checks rollover with the forecast worker stopped. `qualify_study_intake.py` exercises real Add more, pause, Next, duplicate delivery and cutover hold. | Candidate-only in ordinary, with schema-44 rollover again at staged release. Schema-28 retained intake is an additional historical mode. |
| Repertoire replacement, naming, browsing and publication | Workspace catalog, opening edit and publication tests. Mounted `qualify_opening_line.cjs` edit and library selectors, `qualify_gap_resolution.cjs` addressed picker/apply, and Games fork/opening review. Full Gaps and `qualify_repertoire_consistency.cjs` exercise native preview, replay and saves. | Focused ordinary. Full opening, Gaps, Games comparison and native consistency at staged release. |
| Database migration and predecessor preservation | Locked workspace migration and storage tests, schema-37/44 executable paths, and Planning’s rehearsal using a disposable snapshot of the currently installed database and its uploads. Repeated migration and exact retained readback before live stop. | Workspace in ordinary. Both historical binaries and installed-snapshot rehearsal at staged release. |
| Worker shutdown and clean stop | Workspace runtime/writer/Games consumer tests and `qualify_study_order.py` holding a claimed seed across SIGTERM, followed by the forecast worker stop. Planning rehearsal starts candidate with `--no-worker` and requires clean server stop. Current browser fixtures require the exact server clean-stop line and exit zero. Legacy servers and native workers must be live at the requested signal and may finish with SIGTERM or zero. Every mode rejects a prior exit or panic. | Ordinary plus staged release. Tactic-worker SIGTERM exercises process stop. Graceful server drain has separate evidence. |
| Core, board animation, audio and browser behavior | `qualify_data_table.cjs` exercises the installed lockfile Core dependency. Full Study/Opening Chromium includes motion and negative controls. WebKit mounts the desktop board-controls case. Audio checks seven recordings, retry silence, replay and mute. | Core and focused journeys in ordinary. Broader checks run at staged release on the exact built UI. Private mobile runs on the exact merged tree because the managed host has a fixed live private listener. Physical device/audio-route acceptance is separate. |
| Supporting Python tools and managed preflight | Locked uv unit suites for Coverage, opening-miss tools, forecast and pack builder. Planning executes managed install, preflight and schema-37 tests. | Staged release. venv and package failures stop the suite before a receipt can be produced. |

Ordinary logs identify the tested merge tree and successful steps. The staged
release log is hashed and bound to the exact package, predecessor and Planning
gate scripts by the managed release procedure. Missing output, missing mandatory
dependencies, a failing assertion, unexpected fixture exit, timeout and
cancellation all leave the transfer without new passing evidence.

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
