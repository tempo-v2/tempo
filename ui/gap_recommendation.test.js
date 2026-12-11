import test from "node:test";
import assert from "node:assert/strict";
import { recommendGapMove } from "./src/gap_recommendation.js";

const root = (move, white) => ({ first_move: move, score: { kind: "centipawns", white } });
const row = (uci, white, black) => ({ uci, white, black, draws: 0 });
const input = (engine, similarity, masters = [], rated = [], complete = true) => ({
  legal: new Map(engine.map(move => [move.first_move, {}])),
  sources: Object.fromEntries(Object.entries({
    stockfish: { moves: engine }, similar: { moves: similarity, nearbyDistance: 8 },
    masters: { moves: masters }, lichess: { moves: rated, complete },
  }).map(([name, value]) => [name, { value: { kind: "ready", ...value } }])),
});

test("the closest reply must satisfy the inclusive engine margin for either color", () => {
  const matches = [{ first_move: "a2a3", distance: 1 }, { first_move: "b2b3", distance: 8 }];
  const white = [root("e2e4", 50), root("a2a3", 19), root("b2b3", 20)];
  const black = [root("e7e5", -50), root("a2a3", -19), root("b2b3", -20)];
  assert.deepEqual(recommendGapMove(input(white, matches), "white"), { kind: "similar", move: "b2b3" });
  assert.deepEqual(recommendGapMove(input(black, matches), "black"), { kind: "similar", move: "b2b3" });
  const stricter = input(white, matches);
  stricter.sources.similar.value.nearbyDistance = 7;
  assert.deepEqual(recommendGapMove(stricter, "white"), { kind: "none" });
});

test("Masters frequency precedes Stockfish, which needs a verified top-three win rate", () => {
  const roots = [root("e2e4", 50), root("d2d4", 20), root("c2c4", 0), root("g1f3", -10)];
  const rated = [row("e2e4", 2, 8), row("d2d4", 6, 4), row("c2c4", 8, 2), row("g1f3", 5, 5)];
  assert.deepEqual(recommendGapMove(input(roots, [], [row("d2d4", 15, 85), row("e2e4", 5, 8)], rated), "white"),
    { kind: "masters", move: "d2d4" });
  assert.deepEqual(recommendGapMove(input(roots, [], [], rated), "white"), { kind: "none" });
  rated[3] = row("g1f3", 1, 9);
  assert.deepEqual(recommendGapMove(input(roots, [], [], rated), "white"), { kind: "stockfish", move: "e2e4" });
  assert.deepEqual(recommendGapMove(input(roots, [], [], rated, false), "white"), { kind: "none" });
});

test("mate similarity preserves the winner and distance", () => {
  const mate = (move, moves) => ({ first_move: move, score: { kind: "mate", winner: "white", moves } });
  const roots = [mate("e2e4", 2), mate("d2d4", 4), mate("c2c4", 2)];
  const matches = [{ first_move: "d2d4", distance: 1 }, { first_move: "c2c4", distance: 2 }];
  assert.deepEqual(recommendGapMove(input(roots, matches), "white"), { kind: "similar", move: "c2c4" });
});
