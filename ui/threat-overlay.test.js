import { arrowGeometry } from "./board-fixture.js";
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { Chess } from "chess.js";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { installBoardGeometry, pressBoardKey } from "./board-fixture.js";

test("mounted analysis scopes X and keeps threat shapes current and independent", async t => {
  const { outputFiles: [bundle] } = await build({
    stdin: {
      contents: 'export { WorkspaceBoard } from "./src/opening_workspace.jsx"; export { AnalysisBoard, ChessBoard } from "./src/board.jsx";',
      resolveDir: fileURLToPath(new URL(".", import.meta.url)),
    },
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"],
    loader: { ".svg": "dataurl" }, write: false,
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const { AnalysisBoard, ChessBoard, WorkspaceBoard } = module.exports;
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  t.after(installBoardGeometry(window));
  const globals = {
    window, document, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
    ResizeObserver: class { observe() {} disconnect() {} },
    requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ display: "block" }),
  };
  const original = Object.fromEntries(Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
  for (const [key, value] of Object.entries(globals)) {
    Object.defineProperty(globalThis, key, { value, writable: true, configurable: true });
  }
  const root = createRoot(document.querySelector("main"));
  const first = new Chess("rnbqkbnr/pppp1ppp/8/4p3/6P1/5P2/PPPPP2P/RNBQKBNR w KQkq - 0 3");
  const second = new Chess(first.fen());
  second.move("Nh3");
  const third = new Chess(second.fen());
  third.move("Nc6");
  const quiet = new Chess();
  const requests = [];
  let completeSecond;
  const cp = white => ({ kind: "centipawns", white });
  const ready = (uci, san, before, after, extra = []) => Response.json({
    status: "evaluated", steps: [{ uci, san, before, after }, ...extra], stop: "decisive",
  });
  t.mock.method(globalThis, "fetch", async (path, request) => {
    assert.equal(path, "/api/analysis/threat");
    const { fen } = JSON.parse(request.body);
    requests.push({ fen, signal: request.signal });
    if (fen === first.fen()) return ready("d8h4", "Qh4#", cp(-194), { kind: "mate", winner: "black", moves: 1 });
    if (fen === second.fen()) return new Promise(resolve => {
      completeSecond = () => resolve(ready("a2a3", "a3", cp(-50), cp(175)));
    });
    if (fen === third.fen()) return ready("c6d4", "Nd4", cp(100), cp(-50));
    assert.equal(fen, quiet.fen());
    return ready("e7e5", "e5", cp(0), cp(0), [
      { uci: "g8f6", san: "Nf6", before: cp(0), after: cp(-120) },
      { uci: "f8c5", san: "Bc5", before: cp(-120), after: cp(-300) },
    ]);
  });
  const h = createElement;
  const section = id => document.getElementById(id);
  const board = id => section(id).querySelector(".board-display");
  const toggle = id => section(id).querySelector("[data-threat-toggle]");
  const arrows = (id, color) => [...section(id).querySelectorAll(".cg-shapes g path[filter]")]
    .filter(line => line.getAttribute("fill") === color);
  const threat = id => arrows(id, "#b45f50")[0];
  const width = id => arrowGeometry(threat(id)).width * 64;
  const settle = () => act(() => new Promise(resolve => setTimeout(resolve, 140)));
  const frame = () => act(() => new Promise(resolve => requestAnimationFrame(resolve)));
  const render = (game, ordinary, scope = "line") => act(async () => root.render(h(ReactFixture, { game, ordinary, scope })));
  function ReactFixture({ game, ordinary, scope }) {
    const analysis = {
      data: { legal: new Map(), sources: { stockfish: { value: { kind: ordinary } } } },
      arrows: [{ orig: "g1", dest: "h3", brush: "green" }],
    };
    return [
      h("section", { key: "line", id: "line" },
        h(WorkspaceBoard, { identity: scope, orientation: "white", game, analysis, history: [], ply: 0, seek() {} },
          h("input", { "aria-label": "Move notation" }))),
      h("section", { key: "comparison", id: "comparison" },
        h(AnalysisBoard, { identity: "comparison", orientation: "black", game: quiet, locked: true })),
      h("section", { key: "study", id: "study" },
        h(ChessBoard, { identity: "study", orientation: "white", game: quiet })),
    ];
  }
  const key = (element, name = "x", options) => act(async () => pressBoardKey(window, element, name, options));
  try {
    await render(first, "loading");
    await key(board("study"));
    await key(section("line").querySelector("input"));
    await key(board("line"), "x", { altKey: true });
    await key(document.body);
    await settle();
    assert.deepEqual(requests, []);
    assert.equal(toggle("line").getAttribute("aria-pressed"), "false");
    assert.equal(toggle("study"), null);

    await key(section("line").querySelector('[aria-label="Line moves"]'));
    await settle();
    await frame();
    assert.deepEqual(requests.map(entry => entry.fen), [first.fen()],
      "the explicit threat starts while ordinary engine delivery remains pending");
    assert.equal(width("line"), 20);
    assert.match(section("line").querySelector('[role="status"]').textContent, /Black threat · Qh4#/);
    assert.equal(arrows("line", "#4f8a59").length, 1);
    assert.equal(threat("comparison"), undefined);
    await render(first, "unavailable");
    await settle();
    assert.deepEqual(requests.map(entry => entry.fen), [first.fen()],
      "failure of the ordinary engine neither clears nor restarts the threat");
    assert.equal(width("line"), 20);
    const file = arrowGeometry(threat("line")).file;
    await key(board("line"), "f");
    await frame();
    assert.equal(arrowGeometry(threat("line")).file, -file);
    assert.equal(requests.length, 1);
    await render(first, "loading");
    await settle();
    assert.equal(requests.length, 1, "an ordinary retry during the same visit leaves the threat alone");
    assert.equal(width("line"), 20);

    await render(second, "loading");
    await settle();
    assert.equal(requests.at(-1).fen, second.fen());
    assert.equal(threat("line"), undefined);
    await render(third, "loading");
    await settle();
    assert.equal(requests.length, 2, "keep at most one delivery while an obsolete response is outstanding");
    assert.equal(requests.at(-1).signal.aborted, true);
    await act(async () => completeSecond());
    await frame();
    await frame();
    assert.deepEqual(requests.map(entry => entry.fen), [first.fen(), second.fen(), third.fen()]);
    assert.equal(width("line"), 14);

    await render(second, "loading");
    await settle();
    assert.equal(requests.at(-1).fen, second.fen());
    await act(async () => completeSecond());
    await frame();
    assert.equal(width("line"), 17);
    assert.match(section("line").querySelector('[role="status"]').textContent, /White threat · a3/);

    await act(async () => toggle("comparison").click());
    await settle();
    await frame();
    assert.equal(width("comparison"), 8);
    assert.equal(arrows("comparison", "#b45f50").length, 3);
    assert.deepEqual([...section("comparison").querySelectorAll(".threat-number")].map(node => node.textContent), ["1", "2", "3"]);
    assert.match(section("comparison").querySelector(".threat-evaluations").textContent, /Bc5 · −1.20 → −3.00/);
    const label = section("comparison").querySelector('[data-threat-square="e5"]');
    const beforeFlip = label.style.left;
    await key(board("comparison"), "f");
    await frame();
    assert.notEqual(section("comparison").querySelector('[data-threat-square="e5"]').style.left, beforeFlip);
    assert.equal(width("line"), 17);
    await key(board("line"), "x", { repeat: true });
    assert.equal(toggle("line").getAttribute("aria-pressed"), "true");
    await key(board("line"));
    assert.equal(toggle("line").getAttribute("aria-pressed"), "false");
    assert.equal(threat("line"), undefined);
    assert.equal(toggle("comparison").getAttribute("aria-pressed"), "true");

    await act(async () => {
      document.hidden = true;
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
    await frame();
    assert.equal(threat("comparison"), undefined);
    assert.equal(section("comparison").querySelector(".threat-number"), null);
    await act(async () => {
      document.hidden = false;
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
    await settle();
    await frame();
    assert.equal(threat("line"), undefined);
    assert.equal(width("comparison"), 8);
    assert.equal(requests.filter(entry => entry.fen === quiet.fen()).length, 2);
    const beforeCombined = requests.length;
    await act(async () => root.render(h("section", { id: "combined" },
      h(AnalysisBoard, { identity: "combined", game: first, orientation: "white",
        learnerColor: "white", lastMove: ["e7", "e5"], locked: true,
        shapes: [
          { orig: "g1", dest: "h3", brush: "green" },
          { orig: "b1", dest: "c3", brush: "teal", modifiers: { lineWidth: 14 } },
          { orig: "d2", dest: "d4", brush: "slate", modifiers: { lineWidth: 8 } },
        ] }))));
    await act(async () => toggle("combined").click());
    await settle();
    await frame();
    assert.equal(arrows("combined", "#b45f50").length, 2, "opponent move and threat both remain visible");
    assert.equal(arrows("combined", "#4f8a59").length, 1, "correction remains green");
    assert.equal(arrows("combined", "#087f83").length, 1);
    assert.equal(arrows("combined", "#606874").length, 1);
    assert.equal(requests.length, beforeCombined + 1);
    await key(board("combined"), "f");
    await frame();
    assert.equal(arrows("combined", "#b45f50").length, 2);
    assert.equal(requests.length, beforeCombined + 1);

  } finally {
    await act(async () => root.unmount());
    for (const [key, descriptor] of Object.entries(original)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else delete globalThis[key];
    }
  }
});
