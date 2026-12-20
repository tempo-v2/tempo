import React from "react";

const measures = {
  stockfish: { brush: "green", color: "#4f8a59", label: "Stockfish evaluation" },
  similar: { brush: "blue", color: "#4e7ca8", label: "Repertoire similarity" },
  maia: { brush: "maia", color: "#8a62a5", label: "Maia move chance" },
  lichess: { brush: "yellow", color: "#d0a83f", label: "Lichess rated game score" },
  masters: { brush: "red", color: "#b45f50", label: "Masters game score" },
};

function engineScoreKey(score) {
  if (score?.kind === "mate") return score.winner + "/" + score.moves;
  return score?.white;
}

function gameScore(counts, side) {
  const total = counts.white + counts.draws + counts.black;
  return total > 0 ? (counts[side] + counts.draws / 2) / total : undefined;
}

function rankedMoves(measure, value, side) {
  // The engine already ranks legal roots for the side to move, including mates.
  const moves = value.moves ?? [];
  if (measure === "stockfish") {
    return moves.map(move => [move.first_move, engineScoreKey(move.score)]);
  }
  if (measure === "maia") {
    return Object.entries(value.probabilities ?? {}).sort((a, b) => b[1] - a[1]);
  }
  if (measure === "similar") {
    return moves.map(move => [move.first_move, -move.distance]).sort((a, b) => b[1] - a[1]);
  }
  return moves.map(move => [move.uci, gameScore(move, side)])
    .filter(([, score]) => Number.isFinite(score)).sort((a, b) => b[1] - a[1]);
}

export function moveArrows(measure, value, legal, side) {
  if (value?.kind !== "ready") return undefined;

  const shapes = [];
  const paths = new Set();
  let previousScore;
  let lineWidth = 20;
  for (const [uci, score] of rankedMoves(measure, value, side)) {
    if (!legal.has(uci) || score === undefined) continue;
    const path = uci.slice(0, 4);
    if (paths.has(path)) continue;
    paths.add(path);
    if (score !== previousScore) lineWidth = 20 - 3 * shapes.length;
    shapes.push({
      orig: path.slice(0, 2), dest: path.slice(2), brush: measures[measure].brush,
      modifiers: { lineWidth },
    });
    previousScore = score;
    if (shapes.length === 5) break;
  }
  // Draw longer moves first when arrows share an origin and direction.
  // This leaves the nearer arrowhead visible on top of the shared shaft.
  const ray = shape => {
    const dx = shape.dest.charCodeAt(0) - shape.orig.charCodeAt(0);
    const dy = Number(shape.dest[1]) - Number(shape.orig[1]);
    const direction = dx === 0 ? `v${Math.sign(dy)}` : dy === 0 ? `h${Math.sign(dx)}` :
      Math.abs(dx) === Math.abs(dy) ? `d${Math.sign(dx)},${Math.sign(dy)}` : `n${dx},${dy}`;
    return shape.orig + direction;
  };
  const groups = new Map();
  for (const shape of shapes) {
    const key = ray(shape);
    if (!groups.has(key)) groups.set(key, []);
    groups.get(key).push(shape);
  }
  const length = shape => Math.hypot(shape.dest.charCodeAt(0) - shape.orig.charCodeAt(0),
    Number(shape.dest[1]) - Number(shape.orig[1]));
  for (const group of groups.values()) group.sort((a, b) => length(b) - length(a));
  return shapes.map(shape => groups.get(ray(shape)).shift());
}

export function MoveArrowControl({ measure, onMeasure }) {
  const selected = measures[measure];
  const gameScoreSelected = measure === "lichess" || measure === "masters";
  return <div className="controls opening-move-arrows">
    <label>
      {selected && <span aria-hidden="true" style={{ backgroundColor: selected.color }} />}
      Move arrows{" "}
      <select value={measure} onChange={event => onMeasure(event.target.value)}>
        <option value="off">Off</option>
        {Object.entries(measures).map(([source, { label }]) =>
          <option key={source} value={source}>{label}</option>)}
      </select>
    </label>
    {selected && <small>{gameScoreSelected
      ? "Thickest scores best for the side to move. A draw counts as half a win."
      : "Thickest ranks highest."}</small>}
  </div>;
}
