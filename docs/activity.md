# Tempo Activity

Activity reports progress and contention for the running Lean dataset. It retains one hour of minute summaries in process memory. A restart resets timing history and reestablishes the progress baseline from saved checkpoints as the Games runner resumes them.

## Ownership and budgets

- Game detection emits elapsed calculation time. The Games observer receives a job address from the existing runner and reads the committed job state through one read-only connection. It uses at most one indexed page of 64 game addresses per turn, with a 100 ms limit and at least 250 ms between reads. The only inputs are the detector version, job state, existing cursor, archive membership or addressed job-game checkpoints, and collection pause where relevant. It has zero writes and no path to claim work. The first exact retained count establishes a baseline for ETA.
- The emitters accept fixed values and use nonblocking delivery. Each producer process has 1,024 messages of capacity. Cross-process messages are at most 512 bytes, delivered to a datagram socket inside the existing owner-only worker directory. Failed delivery is counted. The collector cannot access the database or affect a worker's admission or result.
- Activity keeps up to 128 cohorts and 60 minute summaries. It serializes a capped 256 KiB snapshot at most once a second. The browser reads the immutable bytes, using the dataset from the existing app context read. The context response supplies the same identity to Activity, so collection needs no startup database read. The browser polls at most once every two seconds while visible. The endpoint is available under existing desktop and private browser access controls. Snapshot expiry, dataset mismatch, or contention return an HTTP error.
- Engine and model owners bracket physical work through completion. Heartbeats carry occupied slots and bounded observed child identities. On macOS the collector samples verified child CPU using the parent and process start identity. CPU uses 100% per core. Reaped-child CPU is cumulative for the producer process.
- Activity presents diagnostic observations. Resource occupation, waits, and CPU can coincide on the timeline. Scheduling, product readiness, and receipt recovery continue to use their existing owners.

## Source inventory

| Measurement | Owner boundary | Unit |
| --- | --- | --- |
| Mate, material, retained fork and capture, pins, skewers, discoveries, and opening feedback | Games runner detector and progress observer | Games or elapsed work |
| Stockfish | Worker admission, engine slot, supervised UCI child | Attempts, physical occupancy, elapsed work |
| SQLite reads and writes | Reader phases, writer delivery and transaction commit | Deliveries, elapsed phases, available step samples |
| Maia | Daily forecast, Coverage and opening evaluation | Physical occupancy and elapsed work |
| Study preparation, opening branches and patterns, nightly gaps, Games runner, book recovery and cues, opening reply edits, staged payload reclamation | Existing background worker turns | Elapsed turns |
| Remaining browser services | Lean browser router, with named Study, Games, Tactics, Openings, Drill and Settings measurements | Requests |
| Remaining shared storage calls | Existing instrumented SQLite delivery boundaries | Deliveries |
| Pure helpers, offline tools, fixtures and tests | Outside the managed runtime service inventory | None |

A dedicated line capture or fork detector is displayed separately from a shared detector that computes those tactics together. Scope is frozen for an exact archive denominator. The observer omits progress for retained sliding archive lanes whose original lower bound is unavailable. Their calculation timing remains visible. Live intake with an open parent reports a growing lower bound until the parent closes. Scope, version, and source identity changes reset the applicable timing baseline.
