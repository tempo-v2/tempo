import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { Chess } from "chess.js";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import {
  decodeContinuation, readContinuation, retainContinuation, settleLineSave, settleReplacement,
} from "./src/opening_continuation.js";

async function analysisModule() {
  const dir = fileURLToPath(new URL(".", import.meta.url));
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: dir,
    stdin: { contents: 'export * from "./src/opening_analysis.jsx";', resolveDir: dir },
    bundle: true, platform: "node", format: "cjs", external: ["react"], write: false,
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  return module.exports;
}

test("mounted Masters results remain available while rated Lichess is stalled", async t => {
  const { OpeningAnalysis } = await analysisModule();
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  const paths = [];
  let rated;
  t.mock.method(globalThis, "fetch", (path, request) => {
    paths.push(String(path).split("?")[0]);
    if (path === "/api/openings/explorer") {
      rated = request.signal;
      return new Promise((_resolve, reject) => {
        rated.addEventListener("abort", () => reject(rated.reason), { once: true });
      });
    }
    return Promise.resolve(Response.json({ moves: [{ uci: "e2e4", white: 9, draws: 5, black: 2 }] }));
  });

  try {
    const game = new Chess();
    await act(async () => root.render(createElement(OpeningAnalysis, {
      enabled: { stockfish: false, similar: false, maia: false, lichess: true, masters: true },
      game, route: { fen: game.fen(), moves: [] }, book: null, next: [],
      onMove: () => {}, setEnabled: () => {}, onSettings: () => {},
    })));
    assert.deepEqual(paths, ["/api/openings/explorer", "https://explorer.lichess.org/masters"]);
    assert.match(document.body.textContent, /16 · 56\.3% \/ 31\.3% \/ 12\.5%/);
  } finally {
    await act(async () => root.unmount());
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.document;
    delete globalThis.window;
  }
  assert.equal(rated.aborted, true);
});

test("a replacement retains exactly its original continuation across tabs", async () => {
  const { window } = parseHTML("<html></html>");
  const priorStorage = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
  const priorNavigator = Object.getOwnPropertyDescriptor(globalThis, "navigator");
  const storage = new Map();
  const priorEvent = globalThis.Event;
  globalThis.window = window;
  globalThis.Event = window.Event;
  Object.defineProperty(globalThis, "localStorage", { configurable: true, value: {
    getItem: key => storage.get(key), setItem: (key, value) => storage.set(key, value),
    removeItem: key => storage.delete(key),
  } });
  Object.defineProperty(globalThis, "navigator", { configurable: true, value: {
    locks: { request: async (_, callback) => callback() },
  } });
  const original = { dataset: "profile", source: "browser", continuationId: "original",
    moves: ["d2d4", "d7d5", "c2c4"], replacementEntry: { command: { request: "a", dataset: "profile" } } };
  try {
    await retainContinuation(original);
    await assert.rejects(retainContinuation({ ...original, continuationId: "different",
      replacementEntry: { command: { request: "b", dataset: "profile" } }, moves: ["e2e4"] }), /Resume/);
    await settleLineSave("profile", "original", null, true);
    assert.deepEqual(decodeContinuation(readContinuation("profile"), "profile"), original);
    await settleReplacement("profile", "original", "different-receipt", true);
    assert.deepEqual(decodeContinuation(readContinuation("profile"), "profile"), original);
    await settleReplacement("profile", "original", "a", true);
    const replaced = { ...original, replacementEntry: null, replacementSaved: true };
    assert.deepEqual(decodeContinuation(readContinuation("profile"), "profile"), replaced);
    const saved = { ...replaced, saveRequest: { dataset: "profile", request: "exact-save", start_at: 2 } };
    await retainContinuation(saved);
    await assert.rejects(retainContinuation(replaced), /Resume/);
    assert.deepEqual(decodeContinuation(readContinuation("profile"), "profile"), saved);
    assert.equal(readContinuation("other-profile"), undefined);
    await settleLineSave("profile", "original", "older-save", true);
    assert.deepEqual(decodeContinuation(readContinuation("profile"), "profile"), saved);
    await settleLineSave("profile", "original", "exact-save", true);
    assert.equal(readContinuation("profile"), undefined);
  } finally {
    delete globalThis.window;
    globalThis.Event = priorEvent;
    if (priorStorage) Object.defineProperty(globalThis, "localStorage", priorStorage);
    else delete globalThis.localStorage;
    Object.defineProperty(globalThis, "navigator", priorNavigator);
  }
});
