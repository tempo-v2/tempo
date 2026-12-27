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

function candidate(score) {
  if (score?.mate === "missed" || score?.mate === "allowed") return true;
  if (score?.loss === null && score.mate === null && score.best) return false;
  if (!Number.isFinite(score?.loss)) throw new Error("Incomplete evaluation");
  return score.loss >= 100;
}

// Check in order so a missing score cannot silently promote a later finding.
export async function scanTurns(plan, previous, evaluate, publish, signal) {
  let state = previous;
  for (const turn of plan.turns.slice(previous.checked)) {
    signal.throwIfAborted();
    const quick = await evaluate(turn.ply, 12);
    signal.throwIfAborted();
    const deep = candidate(quick) ? await evaluate(turn.ply, 20) : null;
    signal.throwIfAborted();
    const hit = deep && candidate(deep) ? { ...turn, ...deep } : null;
    state = { checked: state.checked + 1, first: state.first ?? hit,
      ending: state.ending ?? (turn.ending ? hit : null) };
    publish(state);
  }
}
