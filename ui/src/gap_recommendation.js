function games(row) {
  return row.white + row.black + row.draws;
}

function withinMargin(best, score, side) {
  if (best.kind !== score.kind) return false;
  if (best.kind === "mate") {
    return best.winner === score.winner && best.moves === score.moves;
  }
  const difference = side === "white" ? best.white - score.white : score.white - best.white;
  return difference >= 0 && difference <= 30;
}

// Adapters supply legal, position-scoped results. A source that is still
// loading has precedence over a lower-priority source that is already ready.
export function recommendGapMove({ legal, sources }, side) {
  const stock = sources.stockfish.value;
  const similar = sources.similar.value;
  const masters = sources.masters.value;
  const lichess = sources.lichess.value;
  const roots = stock.kind === "ready" && !stock.incomplete ? stock.moves ?? [] : [];
  const best = roots[0];
  if (stock.kind === "loading" || stock.pending || similar.kind === "loading") return { kind: "loading" };
  if (best && roots.length === legal.size && Number.isFinite(similar.nearbyDistance)) {
    const byDistance = new Map(similar.moves?.map(move => [move.first_move, move.distance]));
    const closest = roots.filter(root => legal.has(root.first_move) &&
      (byDistance.get(root.first_move) ?? Infinity) <= similar.nearbyDistance && withinMargin(best.score, root.score, side))
      .sort((a, b) => byDistance.get(a.first_move) - byDistance.get(b.first_move))[0];
    if (closest) return { kind: "similar", move: closest.first_move };
  }
  if (masters.kind === "loading") return { kind: "loading" };
  const mostPlayed = (masters.moves ?? []).filter(row => legal.has(row.uci) && games(row) > 0)
    .sort((a, b) => games(b) - games(a) || a.uci.localeCompare(b.uci))[0];
  if (mostPlayed) return { kind: "masters", move: mostPlayed.uci };
  if (best && lichess.kind === "loading") return { kind: "loading" };
  if (best && legal.has(best.first_move) && lichess.complete) {
    const rows = (lichess.moves ?? []).filter(row => legal.has(row.uci) && games(row) > 0);
    const bestRated = rows.find(row => row.uci === best.first_move);
    if (bestRated && rows.filter(row =>
      BigInt(row[side]) * BigInt(games(bestRated)) > BigInt(bestRated[side]) * BigInt(games(row)),
    ).length < 3) {
      return { kind: "stockfish", move: best.first_move };
    }
  }
  return { kind: "none" };
}
