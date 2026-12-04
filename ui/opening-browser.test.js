import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";

test("mounted Openings plays while profile confirmation is pending and restores only an idle matching board", async t => {
  const dir = fileURLToPath(new URL(".", import.meta.url));
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: dir, entryPoints: ["src/opening_browser.jsx"],
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"], write: false,
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const { OpeningBrowser } = module.exports;

  for (const { label, edit, dataset, moves, san, selected, failedCheck } of [
    { label: "played move wins over matching storage", edit: "play", dataset: "A", moves: ["a2a3"], san: ["1. a3"], selected: false },
    { label: "starting over counts as an edit", edit: "reset", dataset: "A", moves: [], san: [], selected: false },
    { label: "idle board resumes matching storage", dataset: "A", moves: ["e2e4"], san: ["1. e4"], selected: true },
    { label: "idle board cannot resume another dataset", dataset: "B", moves: [], san: [], selected: false },
    { label: "profile failure and retry preserve local moves", edit: "play", dataset: "A", moves: ["a2a3"], san: ["1. a3"], failedCheck: true },
  ]) {
    await t.test(label, async t => {
      const { window, document } = parseHTML("<html><body><main></main></body></html>");
      window.matchMedia = () => ({ matches: true });
      const storageKey = "tempo-opening-browser";
      const savedBook = { id: "old-repertoire", color: "white", example_line: "Saved opening" };
      const values = new Map([[storageKey, JSON.stringify({ dataset: "A", game: ["e2e4"], gamePly: 1, selected: savedBook })]]);
      const reads = [];
      const writes = [];
      const globals = {
        window, document, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
        requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
        getComputedStyle: () => ({ getPropertyValue: () => "" }),
        ResizeObserver: class { observe() {} disconnect() {} },
        localStorage: { getItem: key => { reads.push(key); return null; } },
        sessionStorage: {
          getItem: key => { reads.push(key); return values.get(key) ?? null; },
          setItem: (key, value) => { writes.push(key); values.set(key, value); },
        },
      };
      const previous = Object.fromEntries(Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
      for (const [key, value] of Object.entries(globals)) {
        Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
      }
      const requests = [];
      let confirmProfile;
      let bookRead;
      t.mock.method(globalThis, "fetch", (path, request) => {
        requests.push(path);
        if (path === "/api/context") return new Promise(resolve => { confirmProfile = resolve; });
        if (path === "/api/openings/browse") {
          bookRead = JSON.parse(request.body);
          return Promise.resolve(Response.json({ kind: "page", books: [] }));
        }
        assert.fail("Unexpected request " + path);
      });
      const root = createRoot(document.querySelector("main"));
      const board = () => document.querySelector('[aria-label="Interactive chessboard"]');
      const played = () => [...document.querySelectorAll('[aria-label="Game moves"] button')].map(button => button.textContent);
      const click = label => [...document.querySelectorAll("button")].find(button => button.textContent === label).click();
      try {
        await act(async () => root.render(createElement(OpeningBrowser, { sounds: { cancel() {}, play() {} } })));
        assert.equal(board()?.getAttribute("aria-disabled"), "false", "board can play before profile confirmation");
        assert.deepEqual(played(), []);
        assert.equal(document.querySelector('[aria-label="Repertoire"]').options.length, 1);
        if (edit) {
          for (const key of ["ArrowUp", "Enter", "ArrowUp", "Enter"]) {
            await act(async () => {
              const event = new window.Event("keydown", { bubbles: true, cancelable: true });
              Object.defineProperty(event, "key", { value: key });
              board().dispatchEvent(event);
            });
          }
          // Chessground delivers a selected move asynchronously.
          await act(() => new Promise(resolve => setTimeout(resolve, 5)));
          assert.deepEqual(played(), ["1. a3"]);
          if (edit === "reset") {
            await act(async () => click("Start over"));
            assert.deepEqual(played(), []);
          }
        }
        assert.deepEqual(requests, ["/api/context"]);
        assert.deepEqual(reads, []);
        assert.deepEqual(writes, []);

        if (failedCheck) {
          await act(async () => confirmProfile(Response.json({ error: "Profile check failed" }, { status: 500 })));
          assert.match(document.querySelector('[role="alert"]').textContent, /Profile check failed/);
          assert.deepEqual(played(), san);
          assert.deepEqual(writes, []);
          await act(async () => click("Retry profile"));
        }
        await act(async () => confirmProfile(Response.json({ dataset })));
        assert.deepEqual(played(), san);
        assert.equal(document.querySelector('[aria-label="Repertoire"]').options.length, selected ? 2 : 1);
        assert.deepEqual(writes, [storageKey]);
        const persisted = JSON.parse(values.get(storageKey));
        assert.equal(persisted.dataset, dataset);
        assert.deepEqual(persisted.game, moves);
        assert.deepEqual(persisted.selected, selected ? savedBook : null);
        for (let tick = 0; tick < 50 && !bookRead; tick += 1) {
          await act(() => new Promise(resolve => setTimeout(resolve, 10)));
        }
        assert.deepEqual(bookRead, { dataset, moves, book: selected ? { id: savedBook.id, color: savedBook.color } : null });
        assert.deepEqual(requests, failedCheck
          ? ["/api/context", "/api/context", "/api/openings/browse"]
          : ["/api/context", "/api/openings/browse"]);
      } finally {
        await act(async () => root.unmount());
        for (const [key, descriptor] of Object.entries(previous)) {
          if (descriptor) Object.defineProperty(globalThis, key, descriptor);
          else delete globalThis[key];
        }
      }
    });
  }
});
