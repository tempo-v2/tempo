import assert from "node:assert/strict";
import { test } from "node:test";
import { setImmediate } from "node:timers/promises";
import { Chess } from "chess.js";
import { mastersResults } from "./src/opening_explorer.js";

const legalMoves = board => new Map(board.moves({ verbose: true })
  .map(move => [move.lan, { san: move.san, castle: move.isKingsideCastle() || move.isQueensideCastle() }]));

test("Masters retry releases a held HTTP error body", async t => {
  let requests = 0;
  let active = 0;
  let maximumActive = 0;
  t.mock.method(globalThis, "fetch", async () => {
    requests++;
    maximumActive = Math.max(maximumActive, ++active);
    return new Response(new ReadableStream({
      start(controller) {
        controller.enqueue(new TextEncoder().encode("Unavailable"));
      },
      async cancel() {
        await setImmediate();
        active--;
      },
    }), { status: 503 });
  });

  const board = new Chess();
  const legal = legalMoves(board);
  for (let attempt = 0; attempt < 3; attempt++) {
    await assert.rejects(mastersResults(board.fen(), legal, AbortSignal.timeout(5000)), {
      message: "Masters results unavailable.",
    });
  }
  assert.equal(requests, 3);
  assert.equal(active, 0);
  assert.equal(maximumActive, 1, "An unfinished 503 body must not overlap a retry");
});

test("Masters castling aliases apply only to legal castling moves", async t => {
  const counts = { white: 5, draws: 2, black: 1 };
  let move = "e1h1";
  t.mock.method(globalThis, "fetch", async () => Response.json({ moves: [{ uci: move, ...counts }] }));

  const castle = new Chess("5k2/8/8/8/8/8/8/4K2R w K - 0 1");
  const castleLegal = legalMoves(castle);
  assert.deepEqual(castleLegal.get("e1g1"), { san: "O-O+", castle: true });
  assert.deepEqual(await mastersResults(castle.fen(), castleLegal), { moves: [{ uci: "e1g1", ...counts }], total: null });

  const queenside = new Chess("4k3/8/8/8/8/8/8/R3K3 w Q - 0 1");
  const queensideLegal = legalMoves(queenside);
  move = "e1a1";
  assert.deepEqual(queensideLegal.get("e1c1"), { san: "O-O-O", castle: true });
  assert.deepEqual(await mastersResults(queenside.fen(), queensideLegal), { moves: [{ uci: "e1c1", ...counts }], total: null });

  const rook = new Chess("1k6/8/8/8/8/8/K7/4R2N w - - 0 1");
  const legal = legalMoves(rook);
  move = "e1h1";
  assert.deepEqual(legal.get("e1g1"), { san: "Rg1", castle: false });
  assert.equal(legal.has("e1h1"), false);
  await assert.rejects(mastersResults(rook.fen(), legal), { message: "Invalid Masters results." });
  legal.get("e1g1").san = "O-O";
  await assert.rejects(mastersResults(rook.fen(), legal), { message: "Invalid Masters results." },
    "Display SAN cannot authorize an alias");
  move = "e1g1";
  assert.deepEqual(await mastersResults(rook.fen(), legal), { moves: [{ uci: "e1g1", ...counts }], total: null });

  const openH1 = new Chess("1k6/8/8/8/8/8/K7/4R3 w - - 0 1");
  const openH1Legal = legalMoves(openH1);
  move = "e1h1";
  assert.deepEqual(openH1Legal.get(move), { san: "Rh1", castle: false });
  assert.deepEqual(await mastersResults(openH1.fen(), openH1Legal), { moves: [{ uci: move, ...counts }], total: null });
});

test("Masters publishes a position total only if every outcome covers the returned moves", async t => {
  const board = new Chess();
  const legal = legalMoves(board);
  const moves = [
    { uci: "e2e4", white: 20, draws: 3, black: 7 },
    { uci: "d2d4", white: 10, draws: 2, black: 3 },
  ];
  let aggregate;
  t.mock.method(globalThis, "fetch", async () => Response.json({ ...aggregate, moves }));
  for (const [counts, total] of [
    [{ white: 40, draws: 20, black: 40 }, 100],
    [{ white: 30, draws: 5, black: 10 }, 45],
    [{ white: 29, draws: 50, black: 21 }, null],
    [{ white: 45, draws: 4, black: 51 }, null],
    [{ white: 50, draws: 41, black: 9 }, null],
    [{ white: 40, draws: 20 }, null],
    [{}, null],
  ]) {
    aggregate = counts;
    assert.deepEqual(await mastersResults(board.fen(), legal), { moves, total }, JSON.stringify(counts));
  }
});
