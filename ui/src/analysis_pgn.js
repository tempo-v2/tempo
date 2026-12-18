import { Chess } from "chess.js";
import { position, play } from "./board.jsx";

// Chess parses every branch on the existing bounded PGN preview operation.
export function analysisPgnRoutes(parsed, anchor) {
  const identity = fen => new Chess(fen || undefined).fen().split(" ").slice(0, 4).join(" ");
  const root = identity(position(anchor).fen());
  const routes = [parsed.main, ...parsed.variations];
  const anchored = routes.map(({ fen, moves }) => {
    if (identity(fen) === identity(anchor.fen) && anchor.moves.every((move, index) => moves[index] === move) && moves.length > anchor.moves.length) return moves;
    if (identity(fen) === root) return [...anchor.moves, ...moves];
    throw new Error("Every PGN branch must continue the original analysis position.");
  });
  return [...new Map(anchored.map(line => [line.join(" "), line])).values()];
}

export function analysisBranchesPgn(fen, branches) {
  const tree = new Map();
  for (const branch of branches) {
    let node = tree;
    for (const movement of branch) {
      if (!node.has(movement)) node.set(movement, new Map());
      node = node.get(movement);
    }
  }
  function render(board, node) {
    const entries = [...node.entries()];
    if (!entries.length) return "";
    function moveText(movement) {
      const next = new Chess(board.fen());
      const number = next.moveNumber() + (next.turn() === "w" ? "." : "...");
      const move = play(next, movement);
      return { next, text: number + " " + move.san };
    }
    const [first, ...others] = entries;
    const main = moveText(first[0]);
    return [main.text, ...others.map(([movement, tail]) => {
      const branch = moveText(movement);
      return "(" + [branch.text, render(branch.next, tail)].filter(Boolean).join(" ") + ")";
    }), render(main.next, first[1])].filter(Boolean).join(" ");
  }
  const start = new Chess(fen || undefined);
  const header = start.fen() === new Chess().fen() ? "" : `[SetUp "1"]\n[FEN "${start.fen()}"]\n\n`;
  return header + render(start, tree) + " *";
}
