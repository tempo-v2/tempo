#!/usr/bin/env bash
# Run against the staged package, from its archived source directory.
set -euo pipefail
cd "$(dirname "$0")/.."
candidate="$PWD/bin/tempo"
worker="$PWD/bin/tempo-tactic-worker"
schema44="$1"
schema37="$2"
stockfish="$3"
for executable in "$candidate" "$worker" "$schema44" "$schema37" "$stockfish"; do
  test -x "$executable"
done
stockfish_version=$("$stockfish" --help)
[[ "$stockfish_version" == "Stockfish 19 by "* ]]
unset TEMPO_QUALIFY_LOCAL_ONLY TEMPO_QUALIFY_DESKTOP_ONLY TEMPO_QUALIFY_SINGLE_PROCESS TEMPO_QUALIFY_CHROME TEMPO_LEAN_WEB_ORIGIN TEMPO_LEAN_WEB_TAILSCALE_LOGIN PYTHONOPTIMIZE
export RUSTUP_TOOLCHAIN=1.98.1

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
output="$scratch/check.log"
export UV_PROJECT_ENVIRONMENT="$scratch/python"
check_output() {
  local marker="$1"
  shift
  "$@" 2>&1 | tee "$output"
  grep -Eq -- "$marker" "$output"
}

check_output 'test review::tests::tactical_answer_replay_owns_the_cutover_reply \.\.\. ok' cargo test --locked --release --workspace
node --test tools/qualification_process.test.cjs
npm --prefix ui ci
npm --prefix tools ci
node tools/node_modules/playwright-core/cli.js install --only-shell chromium
node tools/node_modules/playwright-core/cli.js install webkit
node tools/qualify_data_table.cjs
check_output '^[1-9][0-9]* real-server contextual opening journeys passed' env TEMPO_QUALIFY_LOCAL_ONLY=1 node tools/qualify_opening_line.cjs "$candidate"
check_output '^[1-9][0-9]* mounted feedback journeys passed in chromium' node tools/qualify_study_feedback.cjs
check_output '^[1-9][0-9]* mounted feedback journeys passed in webkit' node tools/qualify_study_feedback.cjs --browser-engine webkit --case desktop_openings_keep_board_controls_in_details
check_output '^Chromium verified all seven recordings' node tools/qualify_board_audio.cjs
check_output '^Packaged Games passed' node tools/qualify_game_feedback.cjs "$candidate"
check_output '^Mounted pictured better capture' node tools/qualify_game_feedback.cjs --fork-review-only "$candidate"
check_output '^Verified CLI solver-first publication' node tools/qualify_tactic_import.cjs "$candidate" "$worker" "$stockfish"
check_output '^Openings consistency:' node tools/qualify_repertoire_consistency.cjs "$candidate" "$worker" "$stockfish"
check_output '^Gaps progress, conflict resolution, and recovery passed' env TEMPO_QUALIFY_STOCKFISH="$stockfish" node tools/qualify_gap_resolution.cjs --candidate-only "$candidate"

python3 tools/qualify_book_miss.py "$candidate"
python3 tools/qualify_study_assessment.py "$candidate"
check_output '^Packaged intake, pause and Next passed' python3 tools/qualify_study_intake.py "$candidate"

check_output '^Ran [1-9][0-9]* tests?' uv run --project tools/python --python 3.12.12 --locked --exact python -m unittest discover -s tools -p 'test_*.py'
check_output '^Ran [1-9][0-9]* tests?' uv run --project tools/python --python 3.12.12 --locked --exact python -m unittest discover -s tools/lichess-packs

check_output 'test (tests::)?native_quick_roots_cover_the_eight_captured_start_positions \.\.\. ok' env TEMPO_TEST_STOCKFISH="$stockfish" cargo test --locked --release -p tempo-stockfish-analysis --bin tempo-tactic-worker -- --ignored
check_output 'test native_cli.* \.\.\. ok' env TEMPO_TEST_STOCKFISH="$stockfish" cargo test --locked --release -p tempo-stockfish-analysis --test contract -- --ignored
candidate_tests=$(cargo test --locked --release --bin tempo --no-run --message-format=json |
  jq -er 'select(.reason == "compiler-artifact" and .target.name == "tempo" and .profile.test and .executable != null) | .executable')
test -x "$candidate_tests"
check_output '^Across replacement, replay of an accepted Answer' python3 tools/qualify_study_order.py "$candidate" "$schema44"
check_output '^Verified mounted Study replay' node tools/qualify_puzzle_repair.cjs "$schema37" "$candidate" "$candidate_tests"
printf '\n%s\n' 'Lean staged qualification passed.'
