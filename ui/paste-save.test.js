import { dispatchTacticCapture, saveTacticCapture, saveEditableTacticCapture, resolveTacticCapture } from "./src/puzzle-journal.js";
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { Chess } from "chess.js";
import { installBoardGeometry } from "./board-fixture.js";

test("Review saves only on submit, retries the exact opening, and captures solver first", async t => {
  const { outputFiles: [bundle] } = await build({
    stdin: {
      contents: 'export { PasteSave } from "./src/paste_save.jsx"; export { Notifications } from "./src/notifications.jsx";',
      resolveDir: fileURLToPath(new URL(".", import.meta.url)),
    },
    bundle: true, platform: "node", format: "cjs", external: ["react", "journal"], write: false,
    plugins: [{ name: "journal", setup(builder) {
      builder.onResolve({ filter: /puzzle-journal\.js$/ }, () => ({ path: "journal", external: true }));
    } }],
  });
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  const restore = installBoardGeometry(window);
  const local = new Map();
  const journal = {
    pendingTacticCapture: async () => null,
    editableTacticCapture: async () => null,
    dispatchTacticCapture, saveTacticCapture,
    resolveTacticCapture,
  };
  window.matchMedia = () => ({ matches: true });
  window.HTMLElement.prototype.showModal = function () { this.setAttribute("open", ""); };
  window.HTMLElement.prototype.close = function () { this.removeAttribute("open"); };
  const root = createRoot(document.querySelector("main"));
  t.after(async () => { await act(async () => root.unmount()); restore(); });
  const values = { document, window, Event: window.Event, IS_REACT_ACT_ENVIRONMENT: true,
    navigator: { locks: { request: async (_, work) => work() } },
    localStorage: { getItem: key => local.get(key) ?? null, setItem: (key, value) => local.set(key, value),
      removeItem: key => local.delete(key) },
    requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout };
  for (const [key, value] of Object.entries(values)) {
    const original = Object.getOwnPropertyDescriptor(globalThis, key);
    Object.defineProperty(globalThis, key, { value, configurable: true });
    t.after(() => original ? Object.defineProperty(globalThis, key, original) : delete globalThis[key]);
  }
  const module = { exports: {} };
  const require = createRequire(import.meta.url);
  new Function("require", "module", "exports", bundle.text)(
    name => name === "journal" ? journal : require(name), module, module.exports);
  const { PasteSave, Notifications } = module.exports;
  const game = new Chess();
  game.move("e4");
  const saves = [];
  const calls = [];
  let retrying = false, receipt = null;
  const book = { id: "book", color: "black", example_line: "Sicilian" };
  t.mock.method(globalThis, "fetch", async (path, init) => {
    calls.push(path);
    if (path.startsWith("/api/tactics/capture-receipts/")) return Response.json(receipt);
    switch (path) {
      case "/api/openings/repertoires?dataset=test&learner_color=black": return Response.json([book]);
      case "/api/openings":
        saves.push(JSON.parse(init.body));
        if (saves.length === 1) throw new Error("lost response");
        return Response.json({ id: "line", repertoire: book });
      case "/api/tactics/capture-context": return Response.json({ dataset: "test" });
      case "/api/tactics/import-options": return Response.json({ format: "generic_pgn", inferred_setup: false,
        starts: [{ setup: false, solver: "black", fen: game.fen() }] });
      case "/api/tactics/capture":
        saves.push(JSON.parse(init.body));
        if (retrying) throw new Error("Response lost");
        assert.deepEqual(currentCommand, saves.at(-1));
        return Response.json({ request: currentCommand.request, id: "one", puzzle: { id: "one" } });
      default: throw new Error("Unexpected request " + path);
    }
  });
  let closed = 0;
  const render = (mode, key = mode, withheld = false) => act(async () => root.render(createElement(Notifications, null, createElement(PasteSave, {
    key, mode, withheld, fen: new Chess().fen(), dataset: "test", moves: ["e2e4"], color: "black",
    line: ["c7c5", "g1f3", "d7d6"], onClose: () => { closed++; },
  }))));
  const submit = () => act(async () => {
    document.querySelector("form").dispatchEvent(new window.Event("submit", { bubbles: true, cancelable: true }));
  });
  await render("gap");
  assert.deepEqual(calls, ["/api/openings/repertoires?dataset=test&learner_color=black"]);
  assert.equal(local.size, 0);
  await act(async () => {
    const select = document.querySelector("select");
    Object.defineProperty(select, "value", { value: "book", configurable: true });
    select.dispatchEvent(new window.Event("change", { bubbles: true }));
  });
  await submit();
  assert.equal(closed, 0);
  assert.equal(local.size, 1);
  assert.deepEqual(saves[0].route.moves, ["e2e4", "c7c5", "g1f3", "d7d6"]);
  assert.equal(saves[0].start_at, 1);
  assert.deepEqual(saves[0].destination, { kind: "existing", repertoire_id: "book" });
  await render("gap", "gap", true);
  assert.ok(!document.querySelector("dialog"));
  await render("gap");
  await submit();
  assert.deepEqual(saves[1], saves[0]);
  assert.equal(local.size, 0);
  assert.equal(closed, 1);
  await render("card");
  await act(() => new Promise(resolve => setTimeout(resolve, 270)));
  assert.equal(saves.length, 2);
  await render("card", "card", true);
  assert.ok(!document.querySelector("dialog"));
  await render("card");
  assert.equal(document.querySelector(".board-display")?.dataset.fen, game.fen());
  assert.equal(document.querySelector("button.primary").disabled, false);
  // A rejected command in a different tab has just left an editable draft.
  const writes = [];
  let currentCommand;
  let other = { input: { pgn: "1. d4 *" } };
  const db = { close() {}, transaction(_, mode) {
    assert.ok(["readonly", "readwrite"].includes(mode));
    let outstanding = 0;
    const store = {
      get([kind]) {
        outstanding++;
        const read = { result: kind === "capture-draft" ? other : currentCommand };
        queueMicrotask(() => {
          read.onsuccess();
          if (--outstanding === 0) tx.oncomplete();
        });
        return read;
      },
      add(command) { writes.push("add"); currentCommand = command; },
      put(draft) { writes.push("put"); other = draft; },
      delete([kind]) {
        writes.push("delete");
        if (kind === "capture-draft") other = undefined;
        else currentCommand = undefined;
      },
    };
    const tx = { objectStore: () => store };
    return tx;
  } };
  globalThis.indexedDB = { open() {
    const request = { result: db };
    queueMicrotask(() => request.onsuccess());
    return request;
  } };
  t.after(() => { delete globalThis.indexedDB; });
  await submit();
  assert.deepEqual(writes, []);
  assert.match(document.querySelector('[role="alert"]').textContent, /previous puzzle/);
  assert.equal(saves.length, 2);
  const legacy = structuredClone(other);
  const rejected = { dataset: "test", request: "reject", input: legacy.input };
  await saveTacticCapture(rejected, legacy);
  const original = await resolveTacticCapture(rejected, legacy);
  assert.ok(original?.revision);
  // A second tab submits and gets the same rejection, creating a new identity.
  const replacement = { ...rejected, request: "replacement" };
  await saveTacticCapture(replacement, structuredClone(original));
  const latest = await resolveTacticCapture(replacement, legacy);
  assert.notEqual(latest.revision, original.revision);
  writes.length = 0;
  for (const stale of [legacy, original]) {
    await assert.rejects(saveTacticCapture(rejected, stale), /previous puzzle/);
    await assert.rejects(saveEditableTacticCapture("test", legacy, stale), /previous puzzle/);
    await assert.rejects(saveEditableTacticCapture("test", null, stale), /previous puzzle/);
  }
  assert.deepEqual(writes, []);
  assert.deepEqual(other, latest);
  await saveEditableTacticCapture("test", null, latest);
  assert.equal(other, undefined);
  await submit();
  assert.equal(closed, 2);
  assert.equal(currentCommand, undefined);
  assert.equal(saves[2].input.first_move_is_setup, false);
  assert.equal(saves[2].input.pgn, `[SetUp "1"]\n[FEN "${game.fen()}"]\n\n1... c5 2. Nf3 2... d6 *`);
  assert.deepEqual(calls.slice(1), ["/api/openings", "/api/openings", "/api/tactics/capture-context",
    "/api/tactics/import-options", "/api/tactics/capture"]);
  retrying = true;
  await render("card", "retry");
  await act(() => new Promise(resolve => setTimeout(resolve, 270)));
  await submit();
  const unresolved = structuredClone(currentCommand);
  assert.deepEqual(saves[3], unresolved);
  await submit();
  assert.deepEqual(saves[4], unresolved);
  // Another tab settles the rejection and discards its draft.
  const rejectedDraft = await resolveTacticCapture(unresolved, { input: unresolved.input });
  await saveEditableTacticCapture("test", null, rejectedDraft);
  await submit();
  assert.equal(saves.length, 5, "superseded command must never be dispatched");
  assert.match(document.querySelector('[role="alert"]').textContent, /another tab/);
  receipt = { request: unresolved.request, id: "accepted", puzzle: { id: "accepted" } };
  await submit();
  assert.equal(closed, 3, "an accepted receipt remains readable after journal settlement");
  assert.equal(saves.length, 5);
  journal.pendingTacticCapture = async () => ({ request: "previous", input: { pgn: "1. d4 *" } });
  await render("card", "another");
  assert.match(document.querySelector('[role="alert"]').textContent, /previous puzzle/);
  assert.equal(document.querySelector("button.primary").disabled, true);
  assert.equal(saves.length, 5);
  assert.equal(calls.at(-1), "/api/tactics/capture-context");
});
