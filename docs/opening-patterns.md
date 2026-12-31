# Opening Patterns

Opening Patterns compares games against the selected repertoire as it is
currently authored. Opening Study history uses the issued answer version. A
changed prepared move keeps its old Study history on a separate row. Games and
Study have separate denominators. Game source filters affect the Games column.
The default period is 30 local Study days. The other available periods are 7 and
90 days. Games without a known played date and predecessor Study records without
a verifiable issued play are outside the dated counts.

Games and Openings supply the selected color, canonical archive mainline, played
day, source, and one repertoire's active authored routes and addressed replies.
The shared opening comparison matches the exact authored prefix from the
canonical root. A game contributes at most one first departure or extension.
An opponent departure becomes a gap when a matching saved line continues at or
after its authored start. Opponent replies are grouped by the position before
the reply and open the editor at the first uncovered learner decision. An
existing authored reply at that decision removes the actionable gap. Learner
misses require a single expected reply on the matched prefix, at or after the
start of a continuing line's authored moves. Setup moves and ambiguous
departures stay available in game replay. Misses group by position and prepared
answer, then show their individual played moves. A complete saved prefix
supplies an extension only when the game contains another learner decision.
Canonical position identities group exact transpositions.

Opening Study's retained-play reader supplies an immutable accepted command
identity, Study day, issued answer version, position, and legal graded play.
It excludes releases that cannot verify those facts, explicit reveals,
ungraded moves, game-generated assessments, and command redeliveries.
The dashboard is the only consumer of the combined pattern. No aggregate
affects a grade, repeat, introduction, or authoring decision.

The prepared evidence and cursors are rebuildable metadata in schema 66.
Games freshness tracks archive membership, canonical play, learner side,
the displayed opponent label, applicable chronology and provider. A source
URL, game round or other unused import metadata leaves prepared evidence current.
Study freshness tracks accepted graded plays in the selected repertoire and
color. The existing Study receipt records that scope on acceptance. Migration
captures a fixed legacy receipt boundary and preparation verifies those older
receipts in bounded pages. New pages use the accepted play scope index.
Preparation is an explicit, coalesced command for one dataset, repertoire, and
color. Choose **Prepare patterns** to start or resume work. Page loads,
status checks, basis changes and returning to the tab only read the latest
report. A failed preparation keeps authorized results visible.
Preparation has one physical worker, four admitted scopes, and a 60-second
deadline including queue waits. Each scoped turn reads at most 16 archived games
or 16 retained Study receipts, uses the existing authored route capture limits,
and has a two-second deadline including writer delivery. Each publication owns
only its addressed projection evidence and cursor. Publication and reclamation
check the addressed dataset inside the writer transaction. Publication also
checks the source revisions. An interrupted preparation resumes from the
persisted cursor for a matching source basis. Old evidence is reclaimed in small
batches. Preparation does not change the archive, authored content, Study state,
Learning, or Queue.

Report reads, example reads and preparation admission checks share the
Opening Patterns route, with one running read and one waiting delivery.
The primary view pool has four workers and eight waiting places across all
its routes. Each read has a 750 ms deadline from admission through encoding
and a two-million-step SQL budget. The report checks only dataset and source
freshness facts before aggregating the prepared projection. It returns at
most 20 rows. Examples return at most 20 occurrences and 32 played-move
counts. Busy reads can be retried. Each source has its own preparing, ready,
and unavailable states. A ready source stays usable if the other one is
preparing or unavailable.

On Openings → Opening Patterns, the controller reads application context and
paged repertoire choices, refreshes the selected report while visible, and
reads examples only for an expanded row. Each repertoire page checks the
context dataset in the same snapshot as its choices. A replacement or a stale
dataset response discards the old scope and reloads application context.
Filter, dataset, readiness, and visibility changes cancel obsolete disposable
reads. Replay and Add line use the existing Games and Openings operations,
with the verified game dataset, recorded game, ply, and selected destination.
The optional page starts no engine or provider work.

Repertoire choices, opening review and position comparison on a replay use
its verified dataset. These reads check the address in their existing bounded
read transaction before reading the game or repertoire. The explicit Compare
command checks the same dataset in the writer transaction before checking the
revision, generation or job admission. A mismatch retires the feedback panel
while the replay remains available.

## Blind Study

Application composition reads Study's withheld positions in the report's
own read transaction. Games checks the matched prefix and first departure.
Completed feedback checks assessed decisions even for a known generation.
When no complete comparison exists, status and Compare omit any verdict.
A retained mismatch-only observation supplies neither a denominator nor a
status hint. The observation stays in storage.
Patterns checks the filtered evidence contributing to the selected report or
detail, including rows beyond the current page. Evaluated totals include fully
matched games and correct Study plays even when no mistake is listed. A later first departure also
confirms earlier matched moves. Schema 127 retains those positions in the
prepared Games evidence and changes its basis so older rows are rebuilt.
The worker retains a comparison trie only for the same dataset, repertoire,
color and numeric line revision. It reads the revision from Catalog in the
same snapshot as the routes. These checks share the
existing SQL and time limits. The background workers need no Study visibility
decision. An affected delivery returns HTTP 409 with
`opening_answer_withheld`, including revalidation of a previously shown
answer. Unrelated reports and game replay remain available. The visible
browser clears denied and obsolete results, rechecks after Study changes and
reloads the report after settlement. No report read changes the exercise.

A backfill verdict such as “followed book” can confirm moves visible in
replay. During blind Study, the status page replaces an affected verdict
with its ordinal and a withheld marker. Unrelated entries remain usable.
Verdict totals are hidden unless the page proves the whole cohort safe.
The CLI exits with status 3 while totals are withheld. Read status again
after settlement. Neither prepare nor apply returns verdict counts.

Status reads decode at most 32 KiB per detail. An unreadable, malformed
or oversized detail stays withheld even after settlement. The stored bytes
remain intact. The other rows and the next page remain available.

The same prefix check applies to a retained authored-book receipt and to
a preview that resolves to that event. A withheld receipt leaves the
accepted request identity intact for recovery without a second assessment.

Every stored detail includes the five archived origin fields, including
null dates, times, precision or URL where appropriate. Chronology exclusions
carry only origin. Evaluated items also carry a zero-based departure ply,
null for no book or a followed line. A followed line may lack a matched
length in older data. Misses require a target, played move and planned
effect. A selected miss has no terminal evidence. A conflict requires the
opening-miss rejection code. Completed effects require a request ID and
priority. A previously processed event found during preparation has just
the request ID. One encountered during apply also has priority.

These checks validate the stored format and intrinsic values. They cannot
reconstruct historical legality from a position ID. Status never consults
the current repertoire to reinterpret a prior decision.
