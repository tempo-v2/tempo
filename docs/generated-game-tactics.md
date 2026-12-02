# Generated game tactics

Games supplies the canonical archived mainline and learner side. Capture and fork scans are separate jobs in the same runner. Each uses the
same detector interface for learner decisions. Capture findings retain
their identities. The fork detector visits
knights, rooks, pawns, bishops, queens and kings in that order. It tests legal
roots where the moved piece threatens two occupied enemy squares and at least
one threat is new. Direct checks can supply one threat. Every legal reply
must allow the same piece a profitable capture of a remaining target in the
pair, even after an immediate legal recapture. The exchange from the
original position must also gain material. Promotions use the resulting
piece. Castling and longer combinations fall outside direct-fork detection.

The runner seals one game per preparation turn under the existing 60-second
deadline and 32 MiB output limit. It applies at most 40 findings and 128
trigger-inclusive rows per turn. A new explicit archive scan uses its frozen
ordinal cutoff. Imports enqueue scans through the existing Games intake.
Existing capture jobs keep their exact versions and checkpoints. A new
archive scan starts both tactic lanes. A failed fork turn cannot prevent
capture findings from being applied or qualified.

Qualification pulls one indexed ready head per finding type, selects by
retry timestamp, game and ply, and resolves ties in favor of captures.
The private worker continues to supply one depth-10 evaluation of all legal
roots with its existing physical slot, deadline and message bounds. Work
tokens bind the dataset, occurrence, finding version, policy, and sealed facts.
Capture tokens retain their existing representation. Qualification records
the same verdict on exact replay. Failed engine work retries independently.
Study receives only published catalog exercises and their issued answers.

Tactics publishes at most one exercise per game and ply. Fork discovery
preserves any occupied occurrence, including a retired capture. Only the
capture lifecycle can revise a capture-owned exercise. A fork exercise names
the piece in the accepted Answer receipt and shows it after the answer.
Publication and the verdict commit together through the application writer.

Schema 47 reconstructs missing capture positions from the archived mainline
under the stopped migration lock. It verifies the canonical position and
played move before storing the FEN in an addressed Games table. Historical
finding rows are preserved byte for byte. Live work discovery reads only its addressed
finding, qualification and dataset identity. Stored verdicts, cards,
attempts and Learning keep their existing identities.
