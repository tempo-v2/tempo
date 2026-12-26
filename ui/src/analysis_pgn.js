import { Chess } from "chess.js";
import { position, play } from "./board.jsx";

class AnchorMismatch extends Error {}

// Chess limits the parsed fragment. The same limit applies after reattaching
// the displayed route, including every alternative in the import.
export const MAX_PLIES = 1024;

// Chess parses every branch on the existing bounded PGN preview operation.
export function analysisPgnRoutes(parsed, anchor) {
  const identity = fen => new Chess(fen || undefined).fen().split(" ").slice(0, 4).join(" ");
  const root = identity(position(anchor).fen());
  const routes = [parsed.main, ...parsed.variations];
  const anchored = routes.map(({ fen, moves }) => {
    if (identity(fen) === identity(anchor.fen) && anchor.moves.every((move, index) => moves[index] === move) && moves.length > anchor.moves.length) return moves;
    if (identity(fen) === root) return [...anchor.moves, ...moves];
    throw new AnchorMismatch("Every PGN branch must continue the original analysis position.");
  });
  if (anchored.some(line => line.length > MAX_PLIES)) {
    throw new Error(`Each line, including the moves already played, must be at most ${MAX_PLIES} half-moves.`);
  }
  return [...new Map(anchored.map(line => [line.join(" "), line])).values()];
}

// An untagged fragment can be legal from both the initial and displayed
// position. Prefer a matching full line, then try the displayed board once.
export async function importAnalysisPgn({ parse, text, anchor, allowContinuation, stillCurrent }) {
  try {
    return analysisPgnRoutes(await parse(text), anchor);
  } catch (failure) {
    const retryable = failure instanceof AnchorMismatch || [400, 422].includes(failure.status);
    if (!allowContinuation || !retryable || !stillCurrent() || !anchor.moves.length ||
        /\[\w+\s+"/.test(text)) throw failure;
    const fen = position(anchor).fen();
    const fragment = await parse(`[SetUp "1"]\n[FEN "${fen}"]\n\n${text}`);
    return analysisPgnRoutes(fragment, anchor);
  }
}

// Keep every distinct leaf when an explored route is extended or another
// import is anchored at the displayed position. The incoming selection stays first.
export function mergeAnalysisBranches(previous, incoming) {
  const routes = [...new Map([...incoming, ...previous].filter(line => line.length)
    .map(line => [line.join(" "), line])).values()];
  const prefix = (short, long) => short.every((move, index) => long[index] === move);
  const leaves = routes.filter(line => !routes.some(other => other.length > line.length && prefix(line, other)));
  const selected = leaves.find(line => prefix(incoming[0], line));
  return selected ? [selected, ...leaves.filter(line => line !== selected)] : leaves;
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
