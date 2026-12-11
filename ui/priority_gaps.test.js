import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { Chess } from "chess.js";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";

test("mounted priority gaps selects one owner and advances on the original save receipt", async t => {
  const dir = fileURLToPath(new URL(".", import.meta.url));
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: dir, entryPoints: ["src/priority_gaps.jsx"], bundle: true, platform: "node",
    format: "cjs", external: ["react", "react-dom"], write: false,
  });
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  const journal = new Map();
  const globals = {
    window, document, IS_REACT_ACT_ENVIRONMENT: true, HTMLElement: window.HTMLElement, Event: window.Event,
    ResizeObserver: class { observe() {} disconnect() {} },
    requestAnimationFrame: handler => setTimeout(handler, 0), cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ display: "block" }),
    navigator: { locks: { request: (_name, work) => Promise.resolve().then(work) } },
    localStorage: { getItem: key => journal.get(key) ?? null,
      setItem: (key, value) => journal.set(key, value), removeItem: key => journal.delete(key) },
  };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
  for (const [key, value] of Object.entries(globals)) Object.defineProperty(globalThis, key, { value, configurable: true, writable: true });
  window.matchMedia = () => ({ matches: true, addEventListener() {}, removeEventListener() {} });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const root = createRoot(document.querySelector("main"));
  const fen = new Chess().fen();
  const gap = (position, moves, books) => ({
    position, color: "white", maia: 0.1, encounters: 2, reached_anchor: 4,
    owners: books.map(repertoire => ({ repertoire, lead_in: { fen, moves } })),
  });
  const fixture = {
    status: "ready", dataset: "profile", generation: "current", disclosure_basis: "private-basis", total: 2,
    gaps: [gap("sicilian", ["e2e4", "c7c5"], ["a", "b"]), gap("queen", ["d2d4", "d7d5"], ["b"])],
    summary: [{ repertoire: "a", name: "Italian" }, { repertoire: "b", name: "My White book" }],
  };
  const saves = [];
  const inspected = [];
  let preview;
  t.mock.method(globalThis, "fetch", async (path, request) => {
    const url = new URL(path, "https://tempo.test");
    const body = request?.body && JSON.parse(request.body);
    const reply = value => Response.json(value);
    switch (url.pathname) {
      case "/api/context": return reply({ dataset: "profile" });
      case "/api/coverage/priority": return reply(body ? { status: "preparing" } : fixture);
      case "/api/coverage/priority/gap": {
        const index = Number(url.searchParams.get("ordinal"));
        const repertoire = url.searchParams.get("repertoire");
        inspected.push([index, repertoire]);
        const row = fixture.gaps[index];
        return reply({ status: "ready", position: row.position, repertoire,
          route: row.owners.find(owner => owner.repertoire === repertoire).lead_in,
          color: row.color, disclosure_basis: fixture.disclosure_basis });
      }
      case "/api/openings/engine-moves": return reply({ status: "unavailable" });
      case "/api/openings/similar-moves": return reply({ status: "ranked", moves: [] });
      case "/api/openings/maia": return reply({ kind: "ready", probabilities: {} });
      case "/api/openings/explorer": return reply({ kind: "needs_token" });
      case "/masters": return reply({ moves: [{ uci: "g1f3", white: 50, draws: 20, black: 30 }] });
      case "/api/coverage/preview":
        preview = body;
        return reply({ command: "accepted-command", new_replies: 1, conflicts: [] });
      case "/api/coverage/save":
        saves.push(request.body);
        return saves.length === 1 ? Response.json({ error: "Response lost" }, { status: 503 })
          : reply({ command: "accepted-command", lines: ["saved-line"] });
      default: throw new Error("Unexpected request " + url);
    }
  });
  const button = pattern => [...document.querySelectorAll("button")].find(item => pattern.test(item.textContent.trim()));
  const waitFor = async pattern => {
    for (let attempt = 0; attempt < 80; attempt++) {
      if (button(pattern)) return button(pattern);
      await act(async () => new Promise(resolve => setTimeout(resolve, 20)));
    }
    assert.fail("Missing button " + pattern + " in " + document.body.textContent);
  };
  try {
    await act(async () => root.render(createElement(module.exports.OpeningGaps)));
    assert.match(document.body.textContent, /Games 2 of 4/);
    await act(async () => button(/^e4 c5$/).click());
    const chosen = await waitFor(/^Confirm Nf3 and next$/);
    assert.equal(chosen.disabled, true);
    await act(async () => {
      const select = document.querySelector("select");
      select.querySelector('[value="b"]').selected = true;
      select.dispatchEvent(new window.Event("change", { bubbles: true }));
    });
    const confirm = await waitFor(/^Confirm Nf3 and next$/);
    await act(async () => confirm.click());
    assert.equal(preview.priority_repertoire, "b");
    assert.match(preview.pgn, /e4 c5 2. Nf3/);
    assert.equal(saves.length, 1);
    await act(async () => button(/^Retry same save$/).click());
    assert.equal(saves.length, 2);
    assert.equal(saves[0], saves[1]);
    assert.deepEqual(inspected.at(-1), [1, "b"]);
    assert.match(document.body.textContent, /Back to list/);
  } finally {
    await act(async () => root.unmount());
    for (const key of Object.keys(globals)) {
      if (previous[key]) Object.defineProperty(globalThis, key, previous[key]);
      else delete globalThis[key];
    }
  }
});
