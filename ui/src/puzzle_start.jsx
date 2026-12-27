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

export function PuzzleStart({ input, moves: parsed, setup, apply, cancel }) {
  const [moves] = useState(() => {
    try { return parsed ?? gameStarts(input); }
    catch (e) { return { error: e.message }; }
  });
  const [index, select] = useState(setup && moves.length > 1 ? 1 : 0);
  return <section className="puzzle-import-fields">
    {moves.error ? <p role="alert">Could not read this game. {moves.error}</p> : <>
      <strong>Where should the puzzle begin?</strong>
      <label>First move to solve<select value={index} onChange={e => select(Number(e.target.value))}>
        {moves.map((move, i) => <option key={i} value={i}>
          {move.before.split(" ")[5]}{move.color === "w" ? ". " : "… "}{move.san}
        </option>)}
      </select></label>
      <ChessBoard identity="puzzle-start" game={new Chess(moves[index].before)} locked shortcutsBlocked
        orientation={moves[index].color === "w" ? "white" : "black"} maxBoardSize={280} />
      <p>The puzzle will include this move and all remaining moves in the game.</p>
      <button type="button" onClick={() => apply(selectedPuzzle(moves, index), moves[index].san)}>Start with {moves[index].san}</button>
    </>}
    <button type="button" onClick={cancel}>Keep original PGN and import options</button>
  </section>;
}
