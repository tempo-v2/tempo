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

export async function scanTurns(plan, previous, evaluate, publish, signal) {
  const records = [...(previous.records ?? [])];
  const save = (index, entry) => {
    records[index] = entry;
    publish(scanState(plan, [...records]));
  };
  // Give later turns a chance before retrying gaps. Never treat a failed
  // evaluation as a clean move or promote a later hit to a definitive first.
  for (let pass = 0; pass < 2; pass++) {
    // A pair of slow confirmations can exhaust the whole budget. Carry
    // turn-local failures across sessions so every other turn gets a chance.
    // Only dispatch order changes. scanState always walks the actual game.
    const failures = index => records[index]?.failures ?? 0;
    const pending = [...plan.turns.keys()].filter(index => !records[index]?.done);
    pending.sort((a, b) => failures(a) - failures(b) || plan.turns[a].ply - plan.turns[b].ply);
    for (const index of pending) {
      const turn = plan.turns[index];
      signal.throwIfAborted();
      let entry;
      try {
        if (!records[index]?.confirm) {
          const quick = await evaluate(turn.ply, scanRules.quick, pass);
          signal.throwIfAborted();
          if (candidate(quick)) save(index, { ...records[index], confirm: true });
          else entry = { done: true };
        }
        if (!entry) {
          const deep = await evaluate(turn.ply, scanRules.deep, pass);
          signal.throwIfAborted();
          entry = { done: true, hit: candidate(deep) ? deep : null };
        }
      } catch (error) {
        signal.throwIfAborted();
        if (error.stopScan) throw error;
        save(index, { ...records[index], failures: Math.min(Number.MAX_SAFE_INTEGER, failures(index) + 1) });
        continue;
      }
      save(index, entry);
    }
  }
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
