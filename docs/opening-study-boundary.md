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

## Opening presentation

Before this change, each action reply committed its final FEN to the imperative
board. A parent layout effect then supplied an earlier position so the opponent
reply could play, creating a backwards motion inside a single accepted segment.

```mermaid
flowchart TD
    A["Study reply"] --> B["Commit final FEN"]
    A --> C["Parent layout effect"]
    C --> D["Commit earlier FEN"]
    D --> E["Play forward"]
    B --> D
```

The presentation cursor now supplies the only FEN that reaches the opening
board. The component instance is keyed by dataset and run. Within it, revision
and local stage distinguish arrival, an optimistic learner move, and each
authoritative playback step. A contiguous successor can add up to two steps.
An accepted learner move keeps its position and cue. An off-route or wrong move
can be silently restored as an explicit correction stage. Reload into a
settled revision renders that position directly.

```mermaid
flowchart TD
    A["Issued exercise and receipt"] --> B["Presentation cursor"]
    C["Catalog label lookup"] --> A
    D["Local learner move"] --> B
    B --> E["Commit one position"]
    E --> F["Wait for visible motion"]
    F --> B
```

| Boundary | Allowed inputs and work | Recovery |
| --- | --- | --- |
| Start, Current and new command view | The opening adapter uses the issued repertoire ID and color for one Catalog primary-key lookup. Catalog owns the display name in `repertoire_choices.example_line`. The view uses the same color as the issued exercise. | An empty or failed lookup omits the label. A readable label is fresh as of projection, and a new receipt keeps its original projection. Replaying a receipt performs no label read and returns the saved reply. |
| Opening client | The cursor consumes the issued FEN, up to two accepted moves, the local move, dataset, run and revision. The existing Study endpoints supply commands and Current. The playback settings read stays with its existing owner. | A label-less receipt settles through its original command identity and triggers Current. A failed journal acknowledgement retries the local acknowledgement without reposting the known response in the open document. After a reload before acknowledgement, the retained command can still resolve through its original receipt. A subsequent view refresh retries only Current. A missing label holds new playback and answer input. A previously verified heading remains visible within the mounted run. A failed manual label refresh leaves the exercise available to exit after the read settles. Command recovery that needs Current still holds continuation until that read succeeds. |
| Shared board playback | Study and Drill submit ordered plies to the same board interface. Core Components 0.2.6 renders staged FEN changes. Each stage captures the browser's piece glide duration for both the renderer and the cursor. The cursor waits a frame, that duration and a terminal frame before allowing another step or input. The saved opening move pause supplies a separate delay before each staged step. | Tab visibility and Capture hold playback and continuation. Cursor timers cancel when the opening run unmounts. A response rerender at the same settled revision adds no motion or sound. A piece glide change during a stage applies to later stages. |

The opening board region places the repertoire heading and **Play shown
move** above the chess squares. The heading wraps beside the correction button and uses the full width above
it on compact screens. Before a staged move starts or answer input becomes
available, the client brings the heading and board into view together if they
fit the viewport. Otherwise it brings the heading into view. The board keeps
its position when the receipt hides the correction button. Study counts,
correction feedback, and Leave remain in the separate panel.

When content changes or the day expires before Advance, the accepted Changed
receipt retains the current index and returns the original prefix position.
The browser settles that receipt and any silent restoration before enabling
Next. A Play that returns Changed and a passive Current read that discovers
invalidation both settle any same-run board restoration before Next. Changed
carries no feedback. Its board restoration uses neither a playback cue nor a
repertoire label.

The added dependency is the opening adapter's read of Catalog's addressed
`repertoire` operation. The pure opening-study crate, Queue selection,
assessment and Learning dependencies, command writes, schema, and persisted
Exercise format retain the same contracts. The browser requests neither the
repertoire list nor authored lines for this view.

The diagnosis and trajectory negative probe use Tempo PR 176 at
`e73bbe52098e4c5fdd7d8d06a91b32fc47b4fe2e`. The current Planning guidance was
read at `44593eab50b549365e07d3a290e8cc45436b1af9`. The installed baseline
was verified separately from the source checkout by matching the launchd
binary path and recorded binary and UI hashes, and reading SQLite schema 37.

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
