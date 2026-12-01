# Queue-independent opening Study

Every selected opening target enters one contextual exercise. Queue returns
`Selected { work, card, kind }`; `work` is an opaque completion ticket. The
application calls the same opening builder for fresh work, pending work,
same-day retries and work retained over a day boundary. There is no source flag,
direct-position opening consumer, singleton exception or compatibility runner.

## User behavior

The exercise starts at the selected card's saved context root and ends with its
selected answer. It never asks an authored suffix beyond that target. A learned
prefix move is recalled on its first contextual encounter that day. The opponent
replies automatically. Later encounters replay exact position/reply versions
already covered that day, including transpositions. The scheduled target is
always assessed even if it already appeared as context.

For Giuoco Piano followed by Two Knights with only the fourth moves due, the first
exercise recalls e4, Nf3 and Bc4 and then tests c3 after ...Bc5. The second replays
the shared prefix and asks its selected fourth move after ...Nf6. Queue order
changes which branch comes first, never how either exercise is constructed.

Correct incidental recall changes only Study coverage. An eligible blind miss or
Reveal creates Again for that contextual decision. A shown unknown prefix is
explicitly ungraded and creates neither Learning nor recall coverage. Guided
correction does not create a second grade. The selected target receives its
normal assessment. Accepted alternatives retain their grade; if an incidental
alternative leaves the saved route, the route move is shown before continuing.

## Ownership

| Owner | Inputs and responsibilities |
| --- | --- |
| Queue | Selects one target, owns its lease, introduction accounting and pending retries. It cannot query Study attempts, phases, cursors or run tables. |
| Opening content adapter | Reads the addressed saved context, canonical positions, exact reply versions, Learning introduction facts and daily Study coverage. It snapshots one target-limited exercise. It cannot query daily plans, prepared queue, reservations or retry tables. |
| `opening-study` crate | Pure progression over steps, actions and coverage facts. Its only dependency is serde; it cannot obtain a database connection, Queue handle or application callback. |
| Application transaction | Delivers the command, persists its exact receipt, accepts any Learning intent and completes the addressed opaque ticket atomically. |
| Learning | Stores accepted schedules and content-versioned next-day obligations. Correct contextual recall never receives Good. |
| Browser | Delivers immutable commands and renders prompt, correction and feedback through the shared board. It does not infer grades from Queue policy. |

Again stores only the failed target's pending obligation and a saved spacing draw.
It never preselects filler or consumes unrelated introductions. Spacing counts
subsequent actual target selections, not contextual moves. Queue may shorten the
spacing only after the independently prepared daily selector is exhausted.
An unfinished Leave yields to one other actual target selection when work is
available, and preserves any independently saved Again obligation.

An issued answer can be accepted while daily preparation is stale. A later Next
can return Preparing. The accepted grade and exact receipt do not depend on that
later selection. Leaving an unfinished opening releases its target back through
the same Queue API and does not create a different presentation mode.
Opening a new day and carrying reserved introductions forward happen only in the
background planner. Next returns Preparing until that work is ready; it never
scans the retained retry backlog or creates the new day inline. Passive Current
reads expose an expired unfinished exercise as changed, with no playable prompt,
so yesterday's deep cursor cannot bypass today's contextual recall. Closing that
exercise releases its target normally; the next exercise starts from its context.

## Retired features and cutover

Schema 37 removes adaptive multi-target grouping, six-target claim windows,
daily-generated authored-route projections, direct-opening setup/autoplay,
rooted/full-route execution variants, singleton fallback flags, speculative
filler decks and the old repeat interpreter. It also removes in-Study repertoire
editing/engine review and optional Games context/opponent lookups. Authoring
remains in the Openings workflows. Tactical single-answer and full-line exercises
retain their separate assessment semantics and shared feedback surface.

The finite migration retains Learning and content, converts pending work and
retries into Queue-owned obligations, adds a lease to an active tactical attempt,
and requeues an unaccepted direct opening for contextual Study. Old active opening
controllers are not resumed. Transient legacy exposure is discarded because the
old issuance path could mark unpractised context as seen.

Accepted opening commands are copied verbatim into `opening_command_archive`.
Exact retries return the saved response with no new effects; the browser settles
an old journal entry and reloads the current exercise without interpreting old
controller state. Unaccepted commands for retired runs are stale. Accepted
ordinary answer receipts remain in their original attempts.

Pending Study edit publications are explicitly closed as failed during cutover,
with their complete accepted payloads retained in `retired_study_edits`. Published
edits stay published. The migration prints the count of any unpublished commands
closed this way. No old editing worker or endpoint remains.

## Verification contract

Regression coverage must exercise the real application consumer, including
fresh selection, saved retries and schema-36 reserved work. It must deny Queue
reads from the opening adapter and Study reads from Queue's actual planner and
selector. Issuance alone must create zero context coverage. Exact receipt replay
must create zero additional effects. Again must select and charge zero unrelated
cards. An unfinished Leave must preserve target work and use the same context
builder next time. An unknown or malformed context must never fall back to a
contextless opening card.
