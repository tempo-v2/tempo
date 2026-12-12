# Generated game tactics

Games supplies the canonical archived mainline and learner side. The Runner
admits independent jobs from the build-time registry for captures, forks,
short mates, skewers, pins and discoveries. Every program receives the same
bounded legal learner decisions, deadline and observation sink. Chess owns the
legal candidates and proofs. Each observation carries its exact archived
position and played move. The Runner owns versions, seals, checkpoints and
retry. The Tactics intake receives addressed evidence and owns qualification
and publication. Capture findings retain their identities. The fork detector visits
knights, rooks, pawns, bishops, queens and kings in that order. It tests legal
roots where the moved piece threatens two occupied enemy squares and at least
one threat is new. Direct checks can supply one threat. Every legal reply
must allow the same piece a profitable capture of a remaining target in the
pair, even after an immediate legal recapture. The exchange from the
original position must also gain material. Promotions use the resulting
piece. Castling and longer combinations fall outside direct-fork detection.

The Runner seals one game of up to 1,024 plies per preparation turn under the
60-second deadline and 32 MiB output limit. It applies at most 40 material
findings or four mate observations and 128 trigger-inclusive rows per turn.
A new explicit archive scan saves up to 16 detector revisions when accepted.
Its first turn installs those lanes under the frozen ordinal cutoff. Imports
enqueue scans through the existing Games intake. Schema 90 preserves the
predecessor lane set for already accepted scans. Older games get the new
detectors through a newly accepted explicit archive scan.
Existing scan jobs keep their exact detector revisions and checkpoints. A
sealed result is validated against its recorded revision. The current
default is used only when admitting new work. A failed unsealed turn releases
its production lease after physical reclamation. A failed complete seal is
parked at its original payload and byte offset. One 32 MiB producer and at
most one parked 32 MiB seal per registered tactic family are allowed. The
256 MiB active Games staging pool and the separate 192 MiB parking pool
permit up to 448 MiB in total for new admissions. A parked seal delays
new production for its own family and leaves other families eligible.
Explicit Retry applies the retained bytes. Revisions of the pin, skewer and
discovery detectors retain separate findings at the same occurrence. Exact
re-delivery preserves the original verdict. Retained repertoire comparisons
use the saved codec and offset. Revision 1 applies mismatch facts. Revision
2 also updates Drill prefix counts and records the original report version.
The displayed result is current only if its comparator and authored basis
match the current ones.

Qualification pulls one indexed ready head per finding lane, including a
shared lane for the three new families. It selects by
retry timestamp, game and ply, and resolves ties in favor of captures.
The private worker continues to supply one depth-10 evaluation of all legal
roots with its existing physical slot, deadline and message bounds. Work
tokens bind the dataset, occurrence, finding version, policy, and sealed facts.
The original capture tokens retain their representation. The finite same-piece recheck uses a separate address. Qualification records
the same verdict on exact replay. Failed engine work retries independently.
Study receives only published catalog exercises and their issued answers.

## Pins, skewers and discoveries

Chess recognizes newly created pins and skewers against legal front targets.
An absolute pin can also explain a capture when it prevents a recapture.
An absolute pin must deny an otherwise possible escape. For relative pins
and skewers, a legal front-piece escape must expose a proved rear capture.
A discovery requires an actual vacated ray from an unmoved bishop, rook or
queen. A king on that opened ray makes it a discovered check. The check can
preserve a capture by preventing a defender from blocking the ray, moving
the threatened piece, or capturing the attacker. The played move and all
legal alternatives compete in the same qualification frame.

Publish a missed unique best root only when the motif explains the payoff
against every legal defense within the existing material horizon. A later
motif conversion must itself gain material after counterplay. An earlier
capture can contribute to the full line's gain. A capture that exploits a
pin or discovered check must retain more material because the claimed
constraint prevents a legal recapture. If an
immediate clean capture could take the same material, compare it and the
candidate in the same depth-14 frame and prefer the capture within 30
centipawns. Ambiguous, played and unproved results retain their Games
finding. Incomplete or expired evidence follows the existing retry rules.

New motif claims rank below short mates, hanging pieces and forks at the
same occurrence. Among qualified new motifs use the shortest proved route
and UCI order for ties. Identical routes prefer skewer, pin, discovered
check, then discovered attack. A preferred published result revises
the same card through an immutable content version. The active attempt,
accepted grade and receipts retain their original versions. The normal
game backlog applies its existing recency and allowance rules. The
optional post-answer comparison stores explicit verified arrow origins
and destinations with that version.

Tactics publishes at most one exercise per game and ply. Fork discovery
can replace a current lower-priority motif claim and preserves other occupied
occurrences, including retired cards. Capture qualification can revise material content, and a proved short mate
can replace either material lesson at that occurrence. Study issues a fork
exercise only when the saved evaluation and Chess verification produce a
connected material-winning route against every legal defense. A connected
material-winning capture may also deliver mate. A fresh finding publishes no
Study exercise if the learner already played a supported solution or the proof
completed without a payoff. Games retains the verified finding in either
case. Publication and the verdict commit together through the application
writer. Study presents a qualified fork with its uniquely best first move and one connected payoff route.
Chess proves the payoff against every legal defense and preserves certified
finishes for the shown defense. The SAN solution and payoff feedback appear
after the terminal result. Blind exercises keep the payoff and its category
concealed.

Capture and fork submissions that can change Study availability use the
same Queue offer interval as automatic mate publication. The writer checks
the current Queue order inside the transaction that would change the catalog
or its prepared work. A verdict that only saves evidence can still commit
while the order is preparing.
A deferred submission records no verdict, failure or retry delay. The worker
retries the same evidence after 250 ms. Busy or lost deliveries keep the
ordinary exact retry interval. An existing committed verdict can replay
without consulting Queue or taking a write lock.

## One missed-capture lesson

A missed-capture card teaches one material gain. When the best root is a clean
detector capture, it can share the lesson with other clean ways to take the
same piece. Each accepted move must score at least +300 centipawns for the
mover in the complete depth-10 frame. The group must include all moves within
30 centipawns of the best move, and the move played in the game must miss the
group. A proved learner mate still takes precedence. The ordinary unique-best
rule governs cases outside this exception.

Study issues one versioned set and accepts any member. The learner sees the
accepted captures and any optional engine preference only after answering.
Schema 72 rechecks the previously committed capture cohort in bounded worker
turns. Complete stored scores skip engine admission. The existing search
budget covers missing or invalid scores. The new verdict and any Catalog
change commit together. Prior worker receipts, attempts, grading and
permanent Study holds are preserved.
When recheck evidence or a local proof establishes a learner mate, publication
records mate precedence for that occurrence and withdraws affected material
from future Study. An already published mate remains eligible. Later capture
and fork publication observes the accepted mate fact. The recheck status
reports mate verdicts and actual material withdrawals separately.

## Exact mates from games

The mate scan independently examines the archived learner turns in order.
Chess proves all immediate mates before considering M2. An M2 root must
leave an immediate mate against every legal defense. The scanner marks the
first miss in a continuous run; a played shortest move leaves the next
position eligible. Catalog uses one standalone mate start per canonical
position and preserves all source occurrences. An independent miss in
another game can supply the M1 inside an M2 from a different game.

Study receives one versioned line per shortest root and a general checkmate
finish rule. The displayed defense is deterministic. Every legal mate at
the final step succeeds. A shorter proved mate or any learner mate in the
complete Stockfish material evidence takes precedence over hanging pieces
and forks. When a qualified material root fits both motifs, hanging piece
takes precedence. Publication changes the current Catalog content within
the addressed occurrence and leaves issued versions and scheduling intact.

Schema 63 temporarily holds retained game-derived cards and schedules a
focused audit plus a frozen archive scan. When the short-mate scan clears a
retained fork with pending capture qualification at the same occurrence, that
card stays held while the scan advances. If an already qualified fork root
also fits a hanging capture and the Capture scan has yet to reach it, the
audit submits that archived decision through the normal Capture intake.
Capture acceptance settles the same audit with its saved verdict. This
retained-card audit can use the accepted fork scores if the capture verdict
does not qualify a hanging capture. Fresh hanging captures require qualifying
Capture evidence. A saved learner mate still takes precedence. Game-tactic detector
lanes use the existing runner. Mate preparation uses one game, 60 seconds,
1,024 plies and 32 MiB. Apply takes at most four findings and 128
trigger-inclusive writes. Stockfish and other tactic jobs can be unavailable
while short mate discovery and Study proceed.

Before applying a nonempty automatic audit or archive backfill batch, the
Games runner gives Study an opportunity to use the prepared order. In the
transaction that would apply the batch, application composition asks Queue
for its current published order and checks that the due and tactic lanes are
ready. This check uses Queue state and works while opening preparation is
unavailable. A current order with a remaining entry gets 500 ms before one
batch may apply. A changed order restarts that window. A stale order or a
consumed partial window is checked again after 250 ms. An empty publication
or a completed order with no remaining offer allows one batch immediately.
Waiting preserves the sealed file, byte offset and archive cursor. Unrelated
Games jobs can still run, and empty scan turns advance without this check.

## Review a missed tactic in Study

The publisher saves one addressed immutable feedback record with the catalog
publication. It contains the legal root scores from the original depth-10
evaluation, the move played in the game, and the verified target pair for a
fork. The published position, preferred move and issued answer version identify a same-piece capture comparison. Earlier singleton captures retain their original feedback address. An issued full-line version identifies the fork solution and targets.

The browser may request `GET /api/study/tactic-feedback/{attempt}?dataset=…`
for a visible, settled `Again` at the first decision. It keys the result by
dataset, attempt and the revealed board and move, cancels obsolete requests,
and does not poll. Study authorizes disclosure only for an accepted incorrect
move at that decision and uses its issued answer. Reveal without a move shares
the settled `Again` result and receives an empty feedback response. A successful
answer and a miss at a later ply have no automatic feedback. The response
contains only the best score, the original
game move and score, a distinct Study move and score, and at most two targets.
The optional read takes one physical slot under the 250 ms and 2 million
SQLite-step limits. It performs no writes and reads no game archive, detector,
job, Queue or Learning state. Loss of the read leaves the saved result and
ordinary correction usable.

Schema 62 uses saved evaluations to qualify retained game tactics and
publishes a new full-line version for each qualifying fork. An active card
without qualifying evidence or a verified fork payoff leaves future Study
availability. A capture with existing pending work can return through its
ordinary qualification. The migration keeps prior full-line versions, issued
attempts, Learning and accepted receipts. It opens no Stockfish process.

Schema 47 reconstructs missing capture positions from the archived mainline
under the stopped migration lock. It verifies the canonical position and
played move before storing the FEN in an addressed Games table. Historical
finding rows are preserved byte for byte. Live work discovery reads only its addressed
finding, qualification and dataset identity. Stored verdicts, cards,
attempts and Learning keep their existing identities.

## Review imported-game forks

Games owns `GET /api/games/forks`. It filters verified direct forks by
forking piece, first import source, source-link website, learner rating in
200-point bands, and time-control class. Time-control class
uses starting seconds plus 40 increments with cutoffs at 3, 8 and 25
minutes. An absent or unsupported tag stays unknown. Schema 49 retains
metadata on import and fills missing values on a compatible reimport.
The stopped migration recovers source from the earliest retained import job.
A website derives from the saved source link.

The list and totals use one read snapshot of the Games archive,
import details and detector roots. Store counts matching roots per game using
the compact partial verified-move index, orders those game totals, and
resolves up to 25 addressed rows from the requested page. Store reads the
qualification owner's explicit verified move, committed with the verdict.
The schema 49 migration recovered that move from the accepted evidence of
qualifying findings, including a verified fork played in the game. The
verified move must match a detector root. Counts cover matching verified
moves and distinct games.
The browse operation performs no writes, decodes no mainline and makes no
engine, provider or Study calls. It admits one read at a time using the
250 ms, 2 million SQL-step and 2 MiB interactive-read limits and returns at
most 25 rows per page. Exceeding the read budget returns view unavailable.

The Games Forks view keys its read by the dataset from `/api/context`,
filters and page. It checks context and refreshes visible results every five
seconds, coalesces rapid filter changes, and cancels obsolete deliveries on
filter changes and unmount. A busy read is retried once while still visible.
The view refreshes on return to visibility. The All games list stays idle in Forks. Opening a
row reads one addressed game through the normal replay endpoint. Both
reads check the dataset in their own snapshot. A mismatch clears the
selection and reloads context. The board opens before the finding. Played continuation uses the full
archived route. The fork branch uses the same prefix and the verified move.
Switching branches has no durable effects.

## Better captures in game replay

Every legal move competes for qualification. A root within 30 CP of the
best move or with the same forced-mate winner makes the finding ambiguous.
An immediate capture has the same standing as every other legal move. If a
unique best root is a capture outside the proposed forks and differs from
the played move, qualification owns a separate replay fact. The writer
stores that fact with the addressed fork verdict. Study capture eligibility
still uses the capture lane's own qualification and publication.

Schema 51 recovers these facts under the stopped migration lock from
retained completed fork verdicts. The same position identity, played-move,
and all-legal-root evidence checks apply. Invalid evidence yields no fact.
Existing verdicts, evidence, cards, queue state, attempts, and receipts stay
intact. No engine analyses are launched by the migration.

The visible, expanded Better captures section reads
`GET /api/games/archive/{id}/better-captures?dataset=…` with the dataset from
application context and confirmed against the game replay snapshot. The
response carries the game and dataset identities and at most 512 addressed
ply/move pairs. Games reads only the dataset and those immutable projections,
using a separate 250 ms, 2 million SQL-step, 2 MiB one-reader lane. The mainline
and archive reads are independent of this view. The panel refreshes while
visible and discards stale responses. Repertoire feedback and Add line are
unavailable while the alternate board branch is displayed.


## Due puzzles

Daily Study and Tactics → From your games offer unstarted and scheduled game
puzzles from the current Study day and the preceding 89 calendar days. The
archived played date determines eligibility. Imported dates with unknown days
and future dates are excluded. Capture and ordinary tactics use their existing
eligibility. Active attempts and accepted retry obligations retain their
identity and recovery path. Older game puzzles and their history stay saved
and can be opened from the puzzle library.

Games supplies the archived date when Catalog publishes or republishes a
puzzle. An archive import alone does not rebuild puzzle eligibility. Store
projects the published date with the puzzle. Queue uses the projected date and its local Study day for
membership. Daily counts and order use the same window, and a changed date
fences a staged or published order. Daily Next uses the prepared head and
the existing addressed issuance path. Explicit Game backlog selection probes
at most 90 date buckets per lane, preserving due-review priority. Neither
consumer reads the game archive, launches analysis, or changes a Learning
schedule to enforce this rule. A stale Daily head follows normal preparation.
