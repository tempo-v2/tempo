// Decode only the previous browser checkpoint. Its original expiry survives import.
import { Chess } from "chess.js";
import { candidate } from "./paste_review.js";

const lifetime = 86400000;
const uci = /^[a-h][1-8][a-h][1-8][qrbn]?$/;

export function decodeLegacyReview(saved, now) {
  const { route, color, expires, records } = saved;
  if (!Number.isFinite(expires) || expires <= now || expires > now + lifetime ||
      !["white", "black"].includes(color) || typeof route.fen !== "string" || route.fen.length > 128 ||
      !Array.isArray(route.moves) || !route.moves.length || route.moves.length > 1024 ||
      !route.moves.every(move => typeof move === "string" && uci.test(move)) ||
      !Array.isArray(records) || records.length > route.moves.length) throw Error();
  return { route: { fen: route.fen, moves: route.moves }, color, expires, records, boundary: saved.boundary };
}

function score(value) {
  if (value?.kind === "centipawns" && Number.isInteger(value.white) &&
      value.white >= -2147483648 && value.white <= 2147483647)
    return { kind: value.kind, white: value.white };
  if (value?.kind === "mate" && ["white", "black"].includes(value.winner) &&
      Number.isInteger(value.moves) && value.moves > 0 && value.moves <= 4294967295)
    return { kind: value.kind, winner: value.winner, moves: value.moves };
  throw Error();
}

function restoreHit(hit, move) {
  const { best, loss, mate } = hit;
  if (!candidate(hit) || typeof best !== "string" || !uci.test(best) || best === move.lan ||
      !(mate === null ? Number.isInteger(loss) : loss === null && ["allowed", "missed"].includes(mate)))
    throw Error();
  const board = new Chess(move.before);
  const played = board.move({ from: best.slice(0, 2), to: best.slice(2, 4), promotion: best[4] });
  if (played.lan !== best) throw Error();
  return { best, loss, mate, bestScore: score(hit.bestScore), playedScore: score(hit.playedScore),
    secondScore: score(hit.secondScore) };
}

export function decodeLegacyRecords(records, plan, history) {
  return records.map((entry, index) => {
    if (entry && (entry.confirm === true || entry.failures !== undefined)) {
      if (Object.keys(entry).some(name => name !== "confirm" && name !== "failures") ||
          ("confirm" in entry && entry.confirm !== true) ||
          ("failures" in entry && (!Number.isSafeInteger(entry.failures) || entry.failures < 1))) return null;
      return entry.confirm ? { confirm:true } : null;
    }
    if (entry?.done !== true || Object.keys(entry).some(name => name !== "hit" && name !== "done")) return null;
    if (entry.hit == null) return { done: true };
    try { return { done: true, hit: restoreHit(entry.hit, history[plan.turns[index].ply]) }; }
    catch { return null; }
  });
}
