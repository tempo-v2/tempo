import React from "react";
import { arrowBrush, arrowColor } from "./arrow_presentation.js";

const measures = {
  stockfish: { brush: arrowBrush.stockfish, label: "Stockfish evaluation" },
  similar: { brush: arrowBrush.similarity, label: "Repertoire similarity" },
  maia: { brush: arrowBrush.maia, label: "Maia move chance" },
  lichess: { brush: arrowBrush.lichess, label: "Lichess rated game score" },
  masters: { brush: arrowBrush.masters, label: "Masters game score" },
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

export function moveArrows(measure, value, legal, side, limit) {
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
    if (score !== previousScore) {
      const minimumWidth = Math.min(5, 21 - limit);
      lineWidth = 20 - (20 - minimumWidth) * shapes.length / Math.max(1, limit - 1);
    }
    shapes.push({
      orig: path.slice(0, 2), dest: path.slice(2), brush: measures[measure].brush,
      modifiers: { lineWidth },
    });
    previousScore = score;
    if (shapes.length === limit) break;
  }
  return shapes;
}

export function MoveArrowControl({ measure, onMeasure, arrows, highlightedMove }) {
  const selected = measures[measure];
  const displayedBrush = arrows?.[0]?.brush;
  const gameScoreSelected = measure === "lichess" || measure === "masters";
  return <div className="controls opening-move-arrows">
    <label>
      {displayedBrush && <span aria-hidden="true" style={{ backgroundColor: arrowColor(displayedBrush) }} />}
      Move arrows{" "}
      <select value={measure} onChange={event => onMeasure(event.target.value)}>
        <option value="off">Off</option>
        {Object.entries(measures).map(([source, { label }]) =>
          <option key={source} value={source}>{label}</option>)}
      </select>
    </label>
    {highlightedMove ? <small>Highlighted move</small> : selected && <small>{gameScoreSelected
      ? "Thickest scores best for the side to move. A draw counts as half a win."
      : "Thickest ranks highest."} Hover or focus a move in the table to hide the other ranked move arrows.</small>}
  </div>;
}
