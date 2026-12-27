import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";

test("Capture previews the server's inferred start and saves without a setup choice", async t => {
  const { outputFiles: [bundle] } = await build({
    stdin: {
      contents: 'export { TacticCapture } from "./src/tactic_capture.jsx";'
        + 'export { Notifications } from "./src/notifications.jsx";',
      resolveDir: fileURLToPath(new URL(".", import.meta.url)),
    },
    bundle: true, platform: "node", format: "cjs", external: ["react", "journal-fixture"],
    plugins: [{
      name: "capture-journal",
      setup(builder) {
        builder.onResolve({ filter: /puzzle-journal\.js$/ }, () => ({ path: "journal-fixture", external: true }));
      },
    }],
    write: false,
  });
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  let hidden = false;
  Object.defineProperty(document, "hidden", { get: () => hidden });
  window.HTMLElement.prototype.showModal = function () { this.setAttribute("open", ""); };
  window.HTMLElement.prototype.close = function () { this.removeAttribute("open"); };
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  const pgn = "1. e4 e5 *";
  const saves = [];
  let contexts = 0;

  try {
    const module = { exports: {} };
    const require = createRequire(import.meta.url);
    const journal = {
      pendingTacticCapture: async () => null,
      editableTacticCapture: async () => ({ input: { pgn, name: "Corner mate" }, message: "", verification: null }),
      saveTacticCapture: async command => { saves.push(command); },
      resolveTacticCapture: async () => {},
    };
    new Function("require", "module", "exports", bundle.text)(
      name => name === "journal-fixture" ? journal : require(name), module, module.exports,
    );
    const { TacticCapture, Notifications } = module.exports;
    t.mock.method(globalThis, "fetch", async (path, init) => {
      switch (path) {
        case "/api/tactics/capture-context":
          if (++contexts === 1) return Response.json({ code: "view_unavailable" }, { status: 503 });
          return Response.json({ dataset: "capture-test" });
        case "/api/tactics/import-options":
          assert.deepEqual(JSON.parse(init.body), { pgn, puzzle_url: "", include_starts: true });
          return Response.json({
            format: "generic_pgn", inferred_setup: true,
            starts: [
              { setup: false, fen: "before-setup", solver: "white" },
              { setup: true, fen: "after-setup", solver: "black", setup_san: "e4" },
            ],
          });
        case "/api/tactics/capture": {
          const command = JSON.parse(init.body);
          assert.deepEqual(command, saves.at(-1));
          return Response.json({ request: command.request, id: "tactic", puzzle: { id: "tactic" } });
        }
        default:
          assert.fail("Unexpected request " + path);
      }
    });
    const views = [];
    await act(async () => {
      root.render(createElement(Notifications, null, createElement(TacticCapture, {
        onSaved: puzzle => views.push(puzzle),
      })));
    });
    const show = value => act(async () => {
      hidden = !value;
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
    await show(false);
    await act(() => new Promise(resolve => setTimeout(resolve, 350)));
    assert.equal(contexts, 1, "a hidden Capture dialog must not retry context");
    await show(true);
    assert.equal(contexts, 2, "resuming the dialog restarts its visible read");
    await act(() => new Promise(resolve => setTimeout(resolve, 250)));

    assert.match(document.querySelector(".puzzle-start-summary").textContent, /Black to move.*e4/);
    assert.equal(document.querySelector("details").hasAttribute("open"), false);
    const nameField = document.querySelector('fieldset > label > input:not([type="file"])');
    assert.equal(nameField?.value, "Corner mate", "the restored name is visible without opening import options");
    assert.equal(document.querySelector('input[type="radio"]'), null);
    assert.equal(document.querySelector("button.primary").disabled, false);
    await act(async () => {
      document.querySelector("form").dispatchEvent(new window.Event("submit", { bubbles: true, cancelable: true }));
    });
    assert.deepEqual(views, [{ id: "tactic" }]);
    assert.deepEqual(saves.map(({ input }) => input), [{
      pgn, name: "Corner mate", puzzle_url: "", format: null, first_move_is_setup: null,
      setup_default: "main_line_parity",
    }]);
  } finally {
    await act(async () => { root.unmount(); });
    for (const key of ["document", "window", "IS_REACT_ACT_ENVIRONMENT"]) delete globalThis[key];
  }
});

test("a chosen Black start keeps only the requested main-line suffix in importer notation", async () => {
  const { outputFiles: [bundle] } = await build({
    entryPoints: [fileURLToPath(new URL("./src/puzzle_start.jsx", import.meta.url))],
    bundle: true, platform: "node", format: "cjs", external: ["react"], write: false,
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(
    createRequire(import.meta.url), module, module.exports);
  const { gameStarts, selectedPuzzle } = module.exports;
  const moves = gameStarts('[Event "Club"]\n\n1. f3 e5 2. g4 Qh4# 0-1');
  const mate = selectedPuzzle(moves, 3);
  assert.match(mate, /\[FEN "rnbqkbnr\/pppp1ppp\/8\/4p3\/6P1\/5P2\/PPPPP2P\/RNBQKBNR b KQkq - 0 2"\]/);
  assert.match(mate, /\n2\.\.\. Qh4# \*$/);
  assert.deepEqual(gameStarts(mate).map(m => m.san), ["Qh4#"]);
  assert.deepEqual(gameStarts(selectedPuzzle(moves, 2)).map(m => m.san), ["g4", "Qh4#"]);
  assert.equal(selectedPuzzle(gameStarts("1. f3 e5 2. g4 Qh4# *"), 3), mate);
  assert.throws(() => gameStarts("1. e4 (1. d4) e5 *"), /one main line/);
  assert.throws(() => gameStarts("x".repeat(8193)), /8 KiB/);
});
