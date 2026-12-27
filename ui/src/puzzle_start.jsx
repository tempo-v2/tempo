import React, { useState } from "react";
import { Chess } from "chess.js";
import { ChessBoard } from "./board.jsx";

// Explicit single-game authoring only. The capture service still validates
// the selected PGN and owns the actual solver start and verification.
export function gameStarts(pgn) {
  if (new Blob([pgn]).size > 8192 || /[()]/.test(pgn))
    throw new Error("Use one main line without variations, up to 8 KiB.");
  const game = new Chess();
  game.loadPgn(pgn);
  if (game.history().length > 256) throw new Error("Choose a shorter game (up to 256 half-moves).");
  const moves = game.history({ verbose: true });
  if (!moves.length) throw new Error("Include the solution moves.");
  return moves;
}

export function selectedPuzzle(moves, index) {
  const game = new Chess(moves[index].before);
  for (const move of moves.slice(index)) game.move(move.san);
  // chess.js writes "2. ...", while the puzzle importer expects "2...".
  return game.pgn().replace(/^(\d+)\. \.\.\. /m, "$1... ");
}

export function StartBoard({ start }) {
  return <ChessBoard identity="puzzle-start" game={new Chess(start.fen)} locked shortcutsBlocked
    orientation={start.solver} maxBoardSize={280} />;
}

export function PuzzleStart({ input, moves: parsed, apply, cancel }) {
  const [moves] = useState(() => {
    try { return parsed ?? gameStarts(input); }
    catch (e) { return { error: e.message }; }
  });
  return <section className="puzzle-import-fields">
    {moves.error ? <p role="alert">Could not read this game. {moves.error}</p> : <>
      <strong>Where should the puzzle begin?</strong>
      <label>First move to solve<select value="" onChange={e => {
        const index = Number(e.target.value);
        apply(selectedPuzzle(moves, index), moves[index].san);
      }}>
        <option value="" disabled>Choose a move to practise</option>
        {moves.map((move, i) => <option key={i} value={i}>
          {move.color === "w" ? "White" : "Black"} plays {move.before.split(" ")[5]}{move.color === "w" ? ". " : "… "}{move.san}
          {i > 0 ? ` (after ${moves[i - 1].san})` : " (starting position)"}
        </option>)}
      </select></label>
      <p>Choose a move to preview its position and include all remaining moves.</p>
    </>}
    <button type="button" onClick={cancel}>Keep original PGN and import options</button>
  </section>;
}
