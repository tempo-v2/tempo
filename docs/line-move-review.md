# Review a move in a saved line

The Library line editor reviews the saved learner reply at the selected board
position or the most recent learner reply before it. Opening the review moves
the board to the position before that reply. It starts one Stockfish lookup for
that FEN and one similarity lookup for the same FEN and the selected repertoire
and side. Similarity excludes the exact position before ranking the nearest
authored example for each legal move. The response still identifies the
active reply at the exact position. A suggestion requires that reply to match
the saved line and selects the closest match among Stockfish's top five legal
moves at depth eight, within 30 centipawns of the best score from the side to
move or matching the best mate score. Scores are displayed from White's side. The engine and
similarity endpoints retain their previous default responses for other callers.

The review reads authored replies within the existing similarity reader's
repertoire, 16,384-reply and 8 MiB limits. Stockfish reads the position through
Chess's bounded standard FEN parser and asks the existing companion for every
legal root. The engine operation retains its existing no-wait admission and
five-second engine deadline. The browser deadlines are 5.5 seconds for
Stockfish and 1.5 seconds for similarity. The requests are read-only.

Load Masters games sends the selected standard FEN to Lichess's Masters
Explorer. The browser sends its CORS Origin header and omits credentials and
referrer. A maximum of
one request runs per review, with a five-second deadline, a 64 KiB response
limit and no sample game payloads. The adapter cancels a failed HTTP response
body before allowing retry. Counts are per legal move. Provider castling aliases
are accepted only for moves Chess identifies as castling. Win, draw and loss
rates are relative to the repertoire side. The Lichess Explorer link opens
that same position with the repertoire orientation and supports rated
games after sign-in. These observed results inform the user's decision and
have no role in ranking the suggestion or authorizing a save.

The review is idle until opened and loads Masters only on request. Changing
the board position, editing moves, closing the review or leaving the editor
cancels pending browser deliveries. Hiding the tab cancels pending deliveries
and lets the user retry. Each reopening reads the current position and
repertoire again. The editor stages a suggested move through the normal local
preview. Saving remains a separate command with the existing line/reply
revision, exact replacement identity and receipt recovery. The Study recovery
editor does not mount the review or request its sources.
