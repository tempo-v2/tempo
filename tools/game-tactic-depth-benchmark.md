# Game tactic depth benchmark

Run this experiment on a stopped, disposable copy of the Tempo database. Build the
Tempo binary from the candidate revision, then export the cohort.

```sh
cargo build --locked --bin tempo
cargo build --locked -p tempo-stockfish-analysis --bin tempo-stockfish-analysis
target/debug/tempo export-game-tactic-depth-cohort /path/to/snapshot.sqlite3 > cohort.json
python3 tools/benchmark_game_tactic_depth.py cohort.json target/debug/tempo-stockfish-analysis /path/to/stockfish searches.sqlite3
```

The export samples up to 150 active game-generated cards using a fixed hash order.
It reads at most 50,001 card identities and uses a 30-second deadline. It exports
the exact short-mate proof for mate cards and the legal roots, issued answers,
and exact defender-mate exclusions at solver positions for material cards. The
export leaves the database untouched.

The runner alternates depths 14, 16, and 18 for individually restricted moves.
For up to 20 distinct follow-up positions it also runs whole-position depths 10
and 14. Tempo's native analysis CLI launches one fresh engine process per
search with one thread, 16 MiB of hash, and a five-second search deadline. The
benchmark accepts up to 4 MiB of cohort data, 25,000 distinct position and root
pairs, 512 KiB per analyzer reply, and a 256 MiB SQLite checkpoint file. It enforces a seven-second wrapper
deadline and aborts the run after terminating the analysis process group if
that deadline or the reply limit is exceeded. Normal searches include a
100 ms cooldown. Reported engine failures get one pass through the retry list.

The checkpoint binds the cohort bytes, analyzer and engine hashes, and search
policy. Each run copies at most 256 MiB per executable to a private temporary
directory and fingerprints the copied bytes. The runner uses those copies
throughout the run, including retries, then removes them. A later invocation
with different executable bytes rejects the checkpoint. Use a new checkpoint
for this revision. It checks the analyzer identity, depth, root coverage,
typed score and variation before recording a complete search. Previous
checkpoints do not attest to all these checks. The supplied evidence archive
remains a reference for comparisons.

Pause with Control-C or SIGTERM and resume with the same command. The active
search settles before pause. A concurrent runner is rejected. Add `--summary-only` to read progress during a run.
The checkpoint contains raw search evidence, including incomplete attempts.
Keep it local if it contains personal game positions.

The preliminary coverage report measures search coverage and wall time through
process reap. It reports missing or unmatched exact mate proofs separately. Use
the full qualification rules to adjudicate answer and continuation changes.
The report alone does not measure Study latency or authorize a production
depth change.
