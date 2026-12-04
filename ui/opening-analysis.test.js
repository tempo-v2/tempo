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

async function analysisModule(component = "opening_analysis") {
  const dir = fileURLToPath(new URL(".", import.meta.url));
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: dir,
    stdin: { contents: `export * from "./src/${component}.jsx";`, resolveDir: dir },
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"], write: false,
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  return module.exports;
}

test("mounted Masters results remain available before profile confirmation and while rated Lichess stalls", async t => {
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
    if (path === "/api/openings/similar-moves") return Promise.resolve(Response.json({ status: "ranked", moves: [] }));
    return Promise.resolve(Response.json({ moves: [{ uci: "e2e4", white: 9, draws: 5, black: 2 }] }));
  });

  try {
    const game = new Chess();
    const props = {
      enabled: { stockfish: false, similar: true, maia: false, lichess: true, masters: true },
      game, route: { fen: game.fen(), moves: [] }, book: { id: "opening", color: "white" }, next: [],
      onMove: () => {}, setEnabled: () => {}, onSettings: () => {},
    };
    await act(async () => root.render(createElement(OpeningAnalysis, props)));
    assert.deepEqual(paths, ["https://explorer.lichess.org/masters"], "unverified profile cannot request either scoped source");
    await act(async () => root.render(createElement(OpeningAnalysis, { ...props, dataset: "A" })));
    assert.deepEqual(paths, ["https://explorer.lichess.org/masters", "/api/openings/similar-moves", "/api/openings/explorer"]);
    assert.match(document.body.textContent, /16 · 56\.3% \/ 31\.3% \/ 12\.5%/);
  } finally {
    await act(async () => root.unmount());
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.document;
    delete globalThis.window;
  }
  assert.equal(rated.aborted, true);
});

test("mounted opening analysis retires only the scoped source that rejects the board dataset", async t => {
  const { OpeningBrowser } = await analysisModule("opening_browser");
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  const session = {
    dataset: "A", game: [], gamePly: 0, analysis: { moves: [], ply: 0 },
    selected: { id: "opening", color: "white", example_line: "Saved opening" },
    sources: { stockfish: true, similar: true, maia: false, lichess: true, masters: false },
  };
  const globals = {
    window, document, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ getPropertyValue: () => "" }),
    ResizeObserver: class { observe() {} disconnect() {} },
    sessionStorage: { getItem: () => JSON.stringify(session), setItem() {} },
    localStorage: { getItem: () => null },
  };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
  for (const [key, value] of Object.entries(globals)) {
    Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
  }
  let root = createRoot(document.querySelector("main"));
  let ratedDataset = "A";
  let similarDataset = "A";
  const rated = [];
  const similar = [];
  const engine = [];
  t.mock.method(globalThis, "fetch", async (path, request) => {
    const body = request.body && JSON.parse(request.body);
    switch (path) {
      case "/api/context": return Response.json({ dataset: "A" });
      case "/api/openings/browse": return Response.json({ kind: "page", books: [] });
      case "/api/openings/engine-moves":
        engine.push(body.fen);
        return Response.json({ status: "evaluated", engine: "Stockfish", depth: 12, lines: [] });
      case "/api/openings/explorer":
        rated.push(body);
        return Response.json(body.dataset === ratedDataset ? { kind: "ready", moves: [
          { uci: body.fen.includes(" b ") ? "e7e5" : "g1f3", white: 22, draws: 4, black: 6 },
        ] } : { kind: "dataset_changed" });
      case "/api/openings/similar-moves":
        similar.push(body);
        return Response.json(body.dataset === similarDataset ? { status: "ranked", moves: [
          { first_move: body.fen.includes(" b ") ? "e7e5" : "g1f3", distance: 43 },
        ] } : { status: "dataset_changed" });
      default: throw new Error("Unexpected request " + path);
    }
  });
  const button = label => [...document.querySelectorAll("button")].find(button => button.textContent === label);
  const click = label => act(async () => {
    const target = button(label);
    assert.ok(target && !target.disabled, label);
    target.click();
  });
  const assertScoped = game => {
    const fen = game.fen();
    assert.deepEqual(rated.at(-1), { dataset: "A", fen });
    assert.deepEqual(similar.at(-1), { dataset: "A", fen, repertoire_id: "opening", color: "white", other_positions: true });
  };
  try {
    await act(async () => root.render(createElement(OpeningBrowser, { sounds: { cancel() {}, play() {} } })));
    const game = new Chess();
    assertScoped(game);
    await click("Show all legal moves");
    ratedDataset = "B";
    await click("e4");
    game.move("e4");
    assertScoped(game);
    assert.match(document.querySelector(".opening-analysis table").textContent, /e5—43—/, "rated mismatch leaves the verified Similar result visible");
    assert.match(document.body.textContent, /profile changed for Lichess rated/);
    assert.doesNotMatch(document.body.textContent, /profile changed for Similar moves/);
    assert.equal(Boolean(button("Retry Lichess rated")), false);

    await click("e5");
    game.move("e5");
    assert.equal(rated.length, 2, "only the rated source stops after its mismatch");
    assert.equal(similar.length, 3);
    assert.equal(similar.at(-1).fen, game.fen());
    assert.equal(engine.at(-1), game.fen(), "independent analysis follows local moves after the mismatch");
    await click("Back to game");
    await click("Analyze position");
    assert.equal(rated.length, 2, "opening the analysis panel cannot retry the rejected rated source");
    assert.equal(similar.length, 4);

    await act(async () => root.unmount());
    ratedDataset = "A";
    rated.length = 0;
    similar.length = 0;
    root = createRoot(document.querySelector("main"));
    await act(async () => root.render(createElement(OpeningBrowser, { sounds: { cancel() {}, play() {} } })));
    await click("Show all legal moves");
    similarDataset = "B";
    await click("e4");
    assert.match(document.body.textContent, /profile changed for Similar moves/);
    assert.doesNotMatch(document.body.textContent, /profile changed for Lichess rated/);
    assert.match(document.querySelector(".opening-analysis table").textContent, /32 · 68\.8%/);
    assert.equal(Boolean(button("Retry Similar moves")), false);
    await click("e5");
    assert.equal(similar.length, 2, "only the Similar source stops after its mismatch");
    assert.equal(rated.length, 3);
    assert.equal(rated.at(-1).fen, game.fen());

    await act(async () => root.unmount());
    const { EditOpening } = await analysisModule("edit_opening");
    root = createRoot(document.querySelector("main"));
    const line = { dataset: "A", id: "line", repertoire_id: "opening", name: "Saved line", color: "white",
      start_at: 0, revision: 1, route: { fen: new Chess().fen(), moves: ["e2e4"] } };
    await act(async () => root.render(createElement(EditOpening, { line, sounds: { cancel() {}, play() {} } })));
    await click("Review 1. e4");
    assert.deepEqual(similar.at(-1), { dataset: "A", fen: line.route.fen,
      repertoire_id: "opening", color: "white", other_positions: true });
    assert.match(document.body.textContent, /profile changed/);
    assert.equal(Boolean(button("Retry repertoire matches")), false);
    assert.match(document.body.textContent, /Stockfish.*Depth 12/);
  } finally {
    await act(async () => root.unmount());
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else delete globalThis[key];
    }
  }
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
