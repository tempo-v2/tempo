import { Chess } from "chess.js";

const square = value => typeof value === "string" && /^[a-h][1-8]$/.test(value);

export function validNote(note) {
  return typeof note?.text === "string" && note.text.length <= 4096 &&
    new TextEncoder().encode(note.text).length <= 4096 &&
    Array.isArray(note.shapes) && note.shapes.length <= 32 &&
    note.shapes.every(shape => Array.isArray(shape) && shape.length === 2 &&
      square(shape[0]) && (shape[1] === null || square(shape[1])));
}

export function validRevision(value) {
  return Number.isSafeInteger(value) && value >= 0;
}

// Validate the move before any board or comparison renders it.
export function mistakeSan({ fen, movement } = {}, color) {
  if (typeof fen !== "string" || !fen || fen.length > 128 ||
      typeof movement !== "string" || !/^[a-h][1-8][a-h][1-8][qrbn]?$/.test(movement)) return null;
  try {
    const board = new Chess(fen);
    if (color && board.turn() !== color[0]) return null;
    const move = board.move({ from: movement.slice(0, 2), to: movement.slice(2, 4), promotion: movement[4] });
    return move.lan === movement ? move.san : null;
  } catch {
    return null;
  }
}
