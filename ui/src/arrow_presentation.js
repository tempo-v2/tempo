import { boardArrowColors } from "@tempo-v2/core-components";

// Tempo assigns presentation meaning; Core owns the actual colors.
export const arrowBrush = Object.freeze({
  opponent: "red",
  threat: "red",
  historicalMistake: "red",
  correction: "green",
  teaching: "yellow",
  stockfish: "green",
  similarity: "blue",
  annotation: "blue",
  highlight: "blue",
  tacticalTarget: "blue",
  maia: "maia",
  lichess: "teal",
  masters: "slate",
});

export function arrowColor(brush) {
  return boardArrowColors[brush];
}
