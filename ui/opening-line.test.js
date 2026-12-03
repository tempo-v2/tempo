import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { Chess } from "chess.js";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";

test("mounted opening Study advances an intermediate grade within the same run", async t => {
  const uiDir = fileURLToPath(new URL(".", import.meta.url));
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: uiDir, entryPoints: ["src/opening_line.jsx"],
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"],
    loader: { ".svg": "dataurl" }, write: false,
  });
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  const globals = {
    window, document, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ getPropertyValue: () => "" }),
    ResizeObserver: class { observe() {} disconnect() {} },
  };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, globalThis[key]]));
  Object.assign(globalThis, globals);
  const requests = [];
  t.mock.method(globalThis, "fetch", async path => {
    requests.push(String(path));
    return Response.json(null);
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const { OpeningLineBoard, decodeOpeningLine } = module.exports;
  const chess = new Chess();
  for (const move of ["e4", "e5", "Nf3", "Nc6", "Bc4", "Bc5"]) chess.move(move);
  const position = () => ({ fen: chess.fen(), legal: chess.moves({ verbose: true }).map(move => move.lan) });
  const beforeReview = chess.fen();
  for (const move of ["c3", "Nf6"]) chess.move(move);
  const beforeRecall = position();
  for (const move of ["d4", "exd4"]) chess.move(move);
  const beforeTeach = position();
  const base = { activity_mode: "opening_line", kind: "opening", result: null,
    dataset: "italian", attempt: 1, color: "white" };
  const line = { run: 1, prompts: 6, repertoire_label: "Italian" };
  const board = document.querySelector("main");
  const root = createRoot(board);
  const commands = [];
  const render = card => root.render(createElement(OpeningLineBoard, {
    card: decodeOpeningLine(card, base.dataset),
    sounds: { play() {}, cancel() {} }, send: command => commands.push(command),
    playbackDelayMs: 0, completionPauseMs: 0,
  }));
  async function waitForAdvance() {
    for (let tick = 0; tick < 180 && !commands.length; tick += 1) {
      await act(() => new Promise(resolve => setTimeout(resolve, 10)));
    }
    assert.deepEqual(commands.splice(0), [{ kind: "advance" }]);
  }
  try {
    await act(async () => render({ ...base, fen: beforeRecall.fen, legal: [],
      opening: { ...line, revision: 7, index: 3, phase: "accepted", role: null, assessment: 21,
        feedback: { before: beforeReview, moves: ["c2c3", "g8f6"], correct: true, rating: "Good", shown: null } },
    }));
    await waitForAdvance();
    await act(async () => render({ ...base, ...beforeRecall,
      opening: { ...line, revision: 8, index: 4, phase: "prompt", role: "recall", feedback: null, assessment: null },
    }));
    assert.match(board.textContent, /Your move/);
    assert.doesNotMatch(board.textContent, /Play b4/);
    await act(async () => render({ ...base, fen: beforeTeach.fen, legal: [],
      opening: { ...line, revision: 9, index: 4, phase: "accepted", role: null, assessment: null,
        feedback: { before: beforeRecall.fen, moves: ["d2d4", "e5d4"], correct: true, rating: null, shown: null } },
    }));
    await waitForAdvance();
    await act(async () => render({ ...base, ...beforeTeach,
      opening: { ...line, revision: 10, index: 5, phase: "prompt", role: "teach", guide: "b2b4",
        feedback: null, assessment: null },
    }));
    assert.match(board.textContent, /Play b4/);
    assert.deepEqual(commands, []);
    assert.ok(requests.every(path => path.includes("/api/study/game-departure")));
  } finally {
    await act(async () => root.unmount());
    for (const [key, value] of Object.entries(previous)) {
      if (value === undefined) delete globalThis[key];
      else globalThis[key] = value;
    }
  }
});
