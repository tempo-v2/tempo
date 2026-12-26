# Tempo Activity

Activity reports progress and contention for the running Lean dataset. It retains one hour of minute summaries in process memory. A restart resets timing history and reestablishes the progress baseline from saved checkpoints as the Games runner resumes them.

## Ownership and budgets

- Game detection emits elapsed calculation time. The Games observer receives a job address from the existing runner and reads the committed job state through one read-only connection. It uses at most one indexed page of 64 game addresses per turn, with a 100 ms limit and at least 250 ms between reads. The only inputs are the detector version, job state, existing cursor, archive membership or addressed job-game checkpoints, and collection pause where relevant. It has zero writes and no path to claim work. The first exact retained count establishes a baseline for ETA.
- The emitters accept fixed values and use nonblocking delivery. Each producer process has 1,024 messages of capacity. Cross-process messages are at most 1,024 bytes, delivered to a datagram socket inside the existing owner-only worker directory. Failed delivery is counted. The collector cannot access the database or affect a worker's admission or result.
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

## Stockfish progress and saved searches

The Stockfish row reports known roots and pending exchange probes from the
shared game qualification lanes, with delayed and paused counts. The observer
reads qualification indexes every two seconds in a 25 ms read-only snapshot.
A separate census advances by at most 2,048 addressed rows in a 10 ms read
every 250 ms. Both readers use the same root and exchange decoders as
qualification. Their deadlines include decoding and the persisted limits bound
each row to 2,048 legal-text characters and 131,072 exchange bytes. The census
shrinks its next page after an interrupted read and releases each snapshot
between turns. The UI shows a lower bound from the current
sample until a census is available. A completed census is labeled approximate
when commits occurred during or since its scan. The retained line
and fork-payoff counts each inspect at most 512 findings and indicate overflow. Retained findings can need inspection before Tempo knows which
ones require Stockfish. Future game scans, retained follow-ups and glyph
sweeps can discover more work. Foreground and verification requests count
when admitted to the managed engine worker.

Unreadable retained root lists and exchange fields are counted as unknown
findings. Readable work keeps its own search count.

Durable scan and qualification owners report committed admissions as fixed
counts. Scan jobs, game scan assignments, retained findings and identified
qualification searches have separate units. Retained collection fallback
reports a finding when its saved record queues work, before interpreting roots.
These counts are never added to the
engine admission count because one item can move through several queues.
A completed scan lane that receives a new game or extends its archive cursor
reports another scan-job admission. An explicit retry reports only the
failed scan lanes actually readmitted. Ordinary yields and recovery resume
accepted work and carry no new admission.
The Games writer returns a claimed transaction's result before a caller can
retry or retire the turn, so the runner can report successful commits without
reading the queue again. Socket submissions report after the savepoint and
enclosing transaction commit. Rollbacks, repeated checkpoints, and evidence
reuse that queues no searches add no search admissions. The Activity stream
is best effort. The read-only observer reestablishes current work independently.

Each managed engine admission emits a count of search positions. The worker
heartbeat reports waiting, in-flight, completed, reused and unsuccessful
positions independently from the bounded event channel. A pair can account
for two positions within one physical slot. Lifetime worker counts reset on
restart. Grouped timing cards show measured calls and summed elapsed intervals.
Intervals can overlap, including commits measured inside writer calls. Recent
timings retain the physical call measurements and show live
child CPU alongside the change in reaped-child CPU across heartbeat samples.

The managed worker derives SHA-256 keys from validated UCI position input and
from the engine build and effective search parameters. The engine binary
contains the managed network weights. The key includes history when supplied,
search limits, effective root coverage and the UCI configuration revision.
The same cache serves game qualification, glyphs, interactive analysis and
verification through the worker. Results must pass the engine adapter's
expected depth, unique root and legal variation checks before reuse. A changed
executable identity disables reuse until the worker is restarted.

The cache subprocess owns two SQLite files in the private tactic worker
directory. The engine worker sends only a digest or a digest and a complete
frame over the existing owner-only socket. The cache has no dataset or
dataset writer handle. Each request has a 64 KiB wire limit, a 50 ms server
deadline, a client budget of up to 30 ms within the original search deadline,
and one physical storage slot. The worker forwards its monotonic deadline so waiting at the socket cannot extend the budget. A disconnected or expired delivery retains
its slot until storage stops. The cache child exits if storage remains
blocked for another 250 ms. The server reaps it and retries after 30 seconds.
Cache readiness and recovery are independent of service readiness.

Lookups make at most two indexed reads. Cold lookups open existing files read-only and leave absent partitions uncreated. A write validates the frame's
32 KiB limit, checks available space, and inserts one frame. Capacity
reclaims up to 32 oldest admissions in the destination partition per
transaction. Reads do not reorder entries. The compact partition stores
one-line frames of at most 1 KiB and has a 3 GiB disk budget. The second
partition has a 1 GiB disk budget. Each budget includes the index and a 4 MiB
rollback journal allowance. Files grow on demand. When free space is below
8 GiB, reads continue and new frames are not written. The managed worker's
32-frame memory cache and single-request coalescing still handle recent
and concurrent work. A miss, timeout, or incompatible frame proceeds
through the engine adapter.

Activity reports evictions and disk write pause. A separate helper samples both cache files and their journals every 15 seconds without opening SQLite or delaying requests. The observer terminates and reaps the helper when its 100 ms budget expires.
It distinguishes memory hits from disk hits and buckets disk reuse by
entry age. Counters are process lifetime observations. Disk reuse of a
schema-101 seed frame has unknown age because the old table retained only
insertion order.

Schema 102 removes the old disposable cache table from the dataset.
Managed cutover may seed the sidecar once from at most 4,096 entries in
the verified stopped predecessor backup. The seed runs before activation
with a ten-second installer timeout. Service availability does not depend
on cache or seed success. Fresh datasets and portable copies can populate
the cache independently. Recovery backups contain the authoritative dataset
and exclude sidecar files. Existing saved game and glyph evidence still
serves its existing consumers.

The game-tactic search backlog includes eligible unfinished work from games
played on or after September 1, 2026. Earlier and undated candidates and saved
scores remain available as history, with no further automatic qualification
admission. Eligibility membership is indexed independently of the score
cursor. The census drops its saved totals when the scope revision changes;
while an addressed date correction is being projected, it withholds an exact
remaining count.
