# Generated game tactics

Games supplies the canonical archived mainline and learner side. On a version 2
tactics scan, Chess returns capture and fork findings for learner decisions.
Capture findings retain their version 1 identity. The fork detector visits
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
Schema 46 advances unsealed predecessor capture work to version 2. A sealed
predecessor game commits from its version 1 payload and advances its job to
version 2 on the final apply. The job retains its cursor. The archive scan
covers games completed under the earlier scanner.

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
the piece after the answer through Study's existing result title.
Publication and the verdict commit together through the application writer.

Schema 46 fills missing capture positions from the archived mainline under
the stopped migration lock. It verifies the canonical position and played
move before persisting the FEN. Live work discovery reads only its addressed
finding, qualification and dataset identity. Stored verdicts, cards,
attempts and Learning keep their existing identities.
