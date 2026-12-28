export function playerColor({ white, black }, settings) {
  const normalize = name => name?.trim().toLowerCase();
  const names = [settings?.chesscom, settings?.lichess].map(normalize).filter(Boolean);
  const matches = [white, black].map(name => names.includes(normalize(name)));
  return matches[0] === matches[1] ? null : matches[0] ? "white" : "black";
}

function endgame(fen) {
  const weights = { q: 9, r: 5, b: 3, n: 3 };
  return [...fen.split(" ")[0].toLowerCase()].reduce((sum, piece) => sum + (weights[piece] ?? 0), 0) <= 26;
}

export function scanPlan(history, color, book) {
  const start = book.kind === "covered" ? history.length : book.ply + Number(book.kind === "miss");
  const turns = [];
  let ending = false;
  history.forEach((move, ply) => {
    ending ||= endgame(move.before);
    if (ply >= start && move.color === color[0]) turns.push({ ply, ending });
  });
  return { turns, ending: ending || endgame(history.at(-1).after) };
}

// Bump version when the meaning of an evaluation or scan plan changes.
export const scanRules = Object.freeze({ version: 1, quick: 12, deep: 20, loss: 100 });

export function candidate(score) {
  if (score?.mate === "missed" || score?.mate === "allowed") return true;
  if (score?.loss === null && score.mate === null && score.best) return false;
  if (!Number.isFinite(score?.loss)) throw new Error("Incomplete evaluation");
  return score.loss >= scanRules.loss;
}

// Each entry corresponds to a planned turn. A pending confirmation preserves
// the depth-12 decision. Only completed entries count toward coverage.
export function scanState(plan, records = []) {
  let checked = 0, first, ending, gap = false, endGap = false;
  for (const [index, turn] of plan.turns.entries()) {
    const entry = records[index];
    if (!entry?.done) {
      gap = true;
      endGap ||= turn.ending;
      continue;
    }
    checked++;
    if (entry.hit) {
      first ??= { ...entry.hit, ...turn, provisional: gap };
      if (turn.ending) ending ??= { ...entry.hit, ...turn, provisional: endGap };
    }
  }
  return { checked, first, ending, records };
}

// Include only the prefix before the review position. The player may have
// continued without claiming either a threefold or a 50-move draw.
export function terminalGap(game, history, start) {
  const fen = game.fen();
  if (game.isInsufficientMaterial() || !game.moves().length || Number(fen.split(" ")[4]) >= 150) return true;
  const identity = value => value.split(" ", 4).join(" ");
  const current = identity(fen);
  let occurrences = 1;
  for (let ply = 0; ply < start; ply++) {
    if (identity(history[ply].before) === current && ++occurrences === 5) return true;
  }
  return false;
}
