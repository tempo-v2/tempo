# Comparative opening questions

## Preparation

Openings publishes pairs of introduced positions of the same learner colour,
across repertoires. All current replies at each position must agree. Distinct
positions and replies, and the existing similarity distance at most eight,
are required. A canonical move includes origin, destination and promotion.
Daily Study has one representative per distinct position. Successful Daily
issue saves the two repertoire choices by position and answer in the same
savepoint as the attempt. These Openings bindings survive publication loss
and record no Learning or practice. For duplicate memberships, preparation
first checks the issued preference, then the previous publication, then
Catalog ID order. Only eligible memberships can supply a representative
and all versions and reset revisions come from current content. Pair identity
includes both representatives, positions, moves, versions, epochs and reset
revisions. Replacing or resetting a representative changes that binding.
Resetting another book removes its practice membership and preserves the
daily pair's schedule. Issued attempts retain their original versions.

Opening Study supplies the first accepted blind Play per decision, including
the guess preceding an ungraded retry. The cursor pages immutable receipts,
ignores unverifiable history, and binds to issued content. Games supplies
dated archive lines. The opening book verifies the first departure against
all current repertoires and effective linked branches. A game contributes
only a learner miss with one authoritative target. An accepted alternative
or an ambiguous departure contributes no miss. A linked reply differing
from the base reply excludes that position from both practice and Daily
Study. Matching replies are harmless. Linked edits invalidate cached game
observations, in-flight publication and unissued comparisons.
Only the latest 90 local days contribute. Comparisons never feed discovery.

Preparation ranks reciprocal substitutions first, then one-way substitutions,
then positions with at least two misses and mutually legal replies. Ties use
substitution count, recency, Study miss rate, structural distance and pair
identity. Both sources contribute verified misses, substitutions and recency.
Games supplies only misses, so the rate divides wrong Study first guesses
across both positions by all Study first guesses across those positions.
It is zero without Study exposure and rounded down to parts per million.
A move matching another answer is evidence of a possible mix-up.
Feedback describes the move and avoids attributing motive. Remaining eligible
pairs support practice and retained schedules.

One optional worker has no request backlog. Each cycle reserves 15 seconds
for discovery, 5 seconds for Queue projection and 500 ms for preparing the
next offer, then idles for 30 seconds. Each operation receives its own
deadline even if the prior one failed. Discovery retains in-memory cursors
between turns. Bounds
are one repertoire page per colour, 16,384 authored replies total, 16,384
pairs and 65,536 observations per source, 16 Study receipts or 32 games per
page, 32 rows per
stage or reclaim transaction, 8 KiB per published pair. Each scope receives
the remaining reply capacity and one lookahead row. An excess row stops
publication before its payload is decoded. Every reply counts, including
duplicate positions and unintroduced answers. The shared game verification book
uses a 32 MiB capture budget under the same deadline. Linked route resolution
allows 128 scopes, 250,000 plies and 100,000 reply reads. Writer admission and
work share 500 ms within the turn. Each optional transaction waits behind
ordinary work and gets zero SQLite lock wait and at most 25 ms before commit.
Store checks shutdown and expiry during SQL and at commit for staging,
publication, cleanup, head recovery and Queue projection. Publication
checks dataset, local day, repertoire, archive, introduction, reset and Study watermarks
before switching generations. Both capture and publication read only
repertoire IDs for each colour, with a 50-address limit and one lookahead.
An excess count or address longer than 256 bytes rejects the snapshot.
Neither step reads repertoire labels or name revisions. Interrupted staging is reclaimed before reuse.
The head records the publication's local Study day. Queue prepares and issues
a new pair only from a publication for today. If discovery fails after
midnight, the previous publication still supports due reviews, retries,
practice, and dirty slot repair. An active attempt resumes from its issued
content. A missing head is rebuilt in the background. An empty generation
hides old offers while bounded reclamation removes orphan generations and
their offers before reuse. This recovery does not write Learning.
Fresh issuance checks
authored revision, both memberships, Learning and reset versions.

## Scheduling and commands

Openings publishes pairs and practice membership before Queue reads the
pair schedules. Queue projects the current publication in separate writer
transactions of up to 32 rows, resuming at the first missing rank. A failed
projection leaves manual practice available. Queue withholds daily comparisons
until projection is complete, then repairs addressed rows from the marker
committed with the first assessment. Losing an offer or
priority row cannot invalidate a grade. Study pins comparison evidence before
the first move. The worker prepares at most one addition
to the daily order, considering at most eight rows in each of three lanes
(retries, due reviews, new pairs). Next resumes first, consumes only an
addressed prepared offer, and continues ordinary work on stale or missing
optional content. No search, game lookup or history reconstruction runs in Next.

At an unscoped Daily Next boundary, an active exercise resumes first.
Queue holds a prepared comparison for a live lease, focused opening request,
immediate priority or unavailable order. A retained opening pass describes
possible continuations only. Its presence after release or restart cannot
reserve the next turn. Otherwise the fresh comparison precedes ordinary
work. The lease atomically requires ten completed cards since the last
Daily comparison and limits introductions to five per local day.

Discovery, manual membership and Daily hydration read introduction by
addressed Learning row existence. Opening schedule revisions have no effect.

POST `/api/study/contrast` accepts dataset, id, practice, revision and either side
(0 or 1) with movement (UCI), or finish=true. POST
`/api/study/contrast/practice` takes dataset, request UUID and the Review
similar positions address. Request limits are 1 KiB and 8 KiB respectively.
The Study writer transaction records issued content, progress and command
receipts. Daily attempts use the Study singleton. Manual attempts use a
separate request identity and cannot reveal an overlapping blind daily move.
Until both guesses are graded, Daily Study hides Last tactic note and closes
an open note if its position matches either issued board, ignoring move clocks.
Unrelated notes remain available. Grading restores access without reopening
the editor.

Visible graded manual practice rechecks the original address with POST
`/api/study/contrast/practice/view` on Study changes, return to visibility
and five seconds after each read. This endpoint only resumes a retained
request. It cannot issue, grade or write. A missing or mismatched identity
returns 409, a withheld pair returns 409 opening_answer_withheld and a
closed pair returns null in the contrast field. Hide obsolete answers,
retain unresolved commands and restore only a matching authorized pair.
One optional slot reserved before JSON extraction has no queue, an 8 KiB input limit, a 250 ms total deadline,
two million SQLite steps and a 2 MiB reply limit.

Study returns a positive opaque attempt id and a boolean practice flag
from the stored purpose set by the issuing operation. Schema 127 backfills
purpose once from the previous request association. Request identifiers
only address resumption. The browser checks this flag against
the caller and journals commands separately per dataset and mode. Commands
must echo the issued mode. Disclosure checks use the addressed attempt and
receipt for that revision, including closed attempts. A mismatched mode
cannot advance an attempt or replay a reply. Replay returns the saved
command result without additional writes. Stale or
conflicting commands return HTTP 409. Current restores unfinished daily play.

Learning advances only the pair, with successive intervals of 1, 3, 7 and
21 days, then graduation. Each pair carries the greatest verified Games
ordinal and Study receipt number across both substitution directions as
a JSON array in that order. A missing source is null, distinct from zero.
With neither source the evidence string is empty. Learning only reactivates
a graduated pair if either value increases beyond its issued value at
graduation. Expiring observations cannot reactivate a pair. Calendar days
order recency independently from these source-specific counters.
A miss resets the interval and saves a random 3–15 distinct other-card
requirement. The ten-card frequency limit still applies. Corrections are
ungraded. Manual practice uses the issued pair identity and first joint verdict. Two
correct guesses leave Learning and Queue untouched. A miss or confirmed
surrender (surrender=true instead of a move) records Again on that pair
alone in the same transaction as progress, receipt and one dirty marker.
Queue drops any prepared offer for that pair before clearing its marker and
checks spacing before offering it again, including practice-only candidates.
A blind overlapping Daily comparison blocks manual disclosure and grading.
After Daily grading, correction, Continue and receipt replay cannot reassess
or clear a newer manual miss. Retained receipts keep their original effects. New manual Again receipts
save accepted_again=true. When disclosure becomes unavailable, exact replay
or resume of that assessment returns only dataset, attempt id, command
revision and status accepted_again_withheld. Refresh resumes the owed
correction once the overlap clears. No earlier ungraded receipt confirms Again.

Schema 116 adds comparison storage and a nullable Study cursor during stopped
migration from 115. Upgrading from 114 first installs the schema 115 opening
edge index from published and staged catalog paths in the same transaction.
Installing comparison storage, including on a fresh database, must create
the singleton publication head before committing the schema. Once installed,
the head is rebuildable. Both stopped migration commands and serving startup
require the comparison layout even when the head is empty. A missing table,
column, required index or checked trigger still fails verification. Neither
migration nor replay rebuilds a generation or synthesizes practice evidence.

Review similar positions displays the authored scan first. An independent,
optional POST `/api/openings/consistency/offers` then retrieves practice
eligibility for that page and up to 24 cross-repertoire offers. Every
repertoire with an introduced, available reply on exactly one board gets its
first 24 pairs in rank order. The opposite board's representative supplies
the partner. The worker stages and reclaims this index in batches of 32,
with at most 2,400 rows per generation. The previous representatives come
from at most two indexed position lookups per duplicated position. Practice stays disabled while offers are unavailable.
The authored report remains usable if this read fails. Starting practice
rechecks the published pair, scope and withheld positions.
