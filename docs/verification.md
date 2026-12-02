# Tempo Lean verification

Use `npm --prefix ui ci` once per checkout and again when its lockfile changes.
Run `tools/check.sh` for these short tests.

- Repertoire similarity uses the real Tempo command.
- The tactic worker and its engine protocol use Rust fixture tests. The
  separate tests requiring host Stockfish remain ignored by default.
- `npm --prefix ui test` runs JavaScript unit tests with Node's test runner.
  Add `*.test.js` cases under `ui` for changed behavior.

Use `tools/check.sh typecheck` for a locked Rust workspace type check. Before
merging, run `tools/check.sh boundary` for the real SQLite Answer replay
and Queue ownership checks. Add tests for affected domain, storage or HTTP
paths. Run a specific Rust case with `cargo test --locked --bin tempo NAME`.

Build changed UI with `npm --prefix ui run build`. Layout and interaction
can be checked manually on a disposable profile. Automated checking does
not install or launch a browser.

Managed qualification verifies the sealed package, rehearses a
migration from the currently installed database, compares retained data
and confirms clean stop. Archived replay suites are retired.
