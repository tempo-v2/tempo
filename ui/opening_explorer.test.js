import assert from "node:assert/strict";
import { once } from "node:events";
import { createServer } from "node:http";
import { test } from "node:test";
import { Chess } from "chess.js";
import { mastersResults } from "./src/opening_explorer.js";

const legalMoves = board => new Map(board.moves({ verbose: true }).map(({ lan, san }) => [lan, san]));

test("Masters retry releases a held HTTP error body", async t => {
  let requests = 0;
  let active = 0;
  let maximumActive = 0;
  const server = createServer((_request, response) => {
    requests++;
    maximumActive = Math.max(maximumActive, ++active);
    response.on("close", () => active--);
    response.writeHead(503);
    response.write("Unavailable");
  }).listen(0, "127.0.0.1");
  t.after(async () => {
    const closed = once(server, "close");
    server.close();
    server.closeAllConnections();
    await closed;
  });
  await once(server, "listening");
  const fetch = globalThis.fetch;
  t.mock.method(globalThis, "fetch", (url, options) =>
    fetch(`http://127.0.0.1:${server.address().port}${url.pathname}${url.search}`, options));

  const board = new Chess();
  const legal = legalMoves(board);
  for (let attempt = 0; attempt < 3; attempt++) {
    await assert.rejects(mastersResults(board.fen(), legal, AbortSignal.timeout(5000)), {
      message: "Masters results unavailable.",
    });
  }
  assert.equal(requests, 3);
  assert.equal(maximumActive, 1, "An unfinished 503 body must not overlap a retry");
});

test("Masters castling aliases apply only to legal castling moves", async t => {
  const counts = { white: 5, draws: 2, black: 1 };
  let move = "e1h1";
  t.mock.method(globalThis, "fetch", async () => Response.json({ moves: [{ uci: move, ...counts }] }));

  const castle = new Chess("5k2/8/8/8/8/8/8/4K2R w K - 0 1");
  assert.equal(legalMoves(castle).get("e1g1"), "O-O+");
  assert.deepEqual(await mastersResults(castle.fen(), legalMoves(castle)), new Map([["e1g1", counts]]));

  const rook = new Chess("1k6/8/8/8/8/8/K7/4R2N w - - 0 1");
  const legal = legalMoves(rook);
  assert.equal(legal.get("e1g1"), "Rg1");
  assert.equal(legal.has("e1h1"), false);
  await assert.rejects(mastersResults(rook.fen(), legal), { message: "Invalid Masters results." });
  move = "e1g1";
  assert.deepEqual(await mastersResults(rook.fen(), legal), new Map([["e1g1", counts]]));

  const openH1 = new Chess("1k6/8/8/8/8/8/K7/4R3 w - - 0 1");
  move = "e1h1";
  assert.equal(legalMoves(openH1).get(move), "Rh1");
  assert.deepEqual(await mastersResults(openH1.fen(), legalMoves(openH1)), new Map([[move, counts]]));
});
