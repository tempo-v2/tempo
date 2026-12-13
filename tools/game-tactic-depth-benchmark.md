# Game tactic depth benchmark

Run this experiment on a stopped, disposable copy of the Tempo database. Build the
Tempo binary from the candidate revision, then export the cohort.

```sh
cargo build --locked --bin tempo
target/debug/tempo export-game-tactic-depth-cohort /path/to/snapshot.sqlite3 > cohort.json
python3 tools/benchmark_game_tactic_depth.py cohort.json /path/to/evidence.zip /path/to/stockfish searches.sqlite3
```

The export samples up to 150 active game-generated cards using a fixed hash order.
It reads at most 50,001 card identities and uses a 30-second deadline. It exports
the exact short-mate proof for mate cards and the legal roots, issued answers,
and exact defender-mate exclusions at solver positions for material cards. The
export leaves the database untouched.

The runner alternates depths 14, 16, and 18 for individually restricted moves.
For up to 20 distinct follow-up positions it also runs whole-position depths 10
and 14. It uses the supplied evidence runner with one fresh engine process per
search, one thread, 16 MiB of hash, a five-second search deadline, and 100 ms
between searches. Failed searches get one pass through the retry list. The
checkpoint binds the cohort bytes, runner and engine hashes, and search policy.

Pause with Control-C or SIGTERM and resume with the same command. A concurrent
search process is rejected. Add `--summary-only` to read progress during a run.
The checkpoint contains raw search evidence, including incomplete attempts.
Keep it local if it contains personal game positions.

The completion report measures search coverage and time to engine output. Use
the full qualification rules to adjudicate answer and continuation changes.
The report alone does not measure Study latency or authorize a production
depth change.
