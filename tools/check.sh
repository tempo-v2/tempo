#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
case "${1:-develop}" in
  develop)
    cargo test --locked --test repertoire_similarity
    cargo test --locked -p tempo-stockfish-analysis --bin tempo-tactic-worker --test contract
    exec npm --prefix ui test
    ;;
  typecheck) exec cargo check --locked --workspace --tests ;;
  boundary)
    output=$(mktemp)
    trap 'rm -f "$output"' EXIT
    check_boundary() {
      cargo test --locked --bin tempo "$1" -- --exact > "$output" || { cat "$output"; exit 1; }
      cat "$output"
      grep -Fxq "test $1 ... ok" "$output"
    }
    check_boundary review::tests::tactical_answer_replay_owns_the_cutover_reply
    check_boundary queue_store::tests::opening_daily_preparation_and_selection_cannot_read_study_state
    ;;
  *) printf 'usage: %s [develop|typecheck|boundary]\n' "$0" >&2; exit 2 ;;
esac
