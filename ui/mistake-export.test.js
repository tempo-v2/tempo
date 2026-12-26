import assert from "node:assert/strict";
import { test } from "node:test";
import { Chess } from "chess.js";
import { build } from "esbuild";
import { createRequire } from "node:module";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { readMistakes } from "./src/mistake_pgn.js";

test("mounted downloads remain independent of import recovery", async t => {
  const { outputFiles: [bundle] } = await build({
    entryPoints: [new URL("./src/repertoire_notes.jsx", import.meta.url).pathname],
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"], write: false,
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const { RepertoireNotes } = module.exports;
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  t.after(() => act(() => root.unmount()));
  const scope = { dataset: "test", repertoire: "book", color: "white" };
  const fen = new Chess().fen();
  const note = { fen, movement: "d2d4", note: { text: "Wait", shapes: [] } };
  const snapshot = { lines: [{ fen, moves: ["e2e4"] }], notes: [{ ...note, revision: 1 }] };
  const pending = JSON.stringify({ ...scope, request: "a".repeat(32), notes: [{ ...note, expected: 0 }] });
  const downloads = [];
  t.mock.method(URL, "createObjectURL", blob => {
    downloads.push(blob);
    return "blob:download";
  });
  const requests = [];
  const delayed = Promise.withResolvers();
  let exportSignal;
  let holdExport = false;
  let badPreview = false;
  t.mock.method(globalThis, "fetch", async (path, init) => {
    requests.push(path);
    if (holdExport && !init.body) {
      exportSignal = init.signal;
      return delayed.promise;
    }
    if (path === "/api/openings/mistake-notes") {
      assert.equal(init.body, pending);
      return Response.json({ request: JSON.parse(pending).request, saved: 1 });
    }
    if (badPreview) return Response.json({ notes: [{ ...note, revision: 1, note: { text: "Old", shapes: [null] } }] });
    if (init.body) assert.deepEqual(JSON.parse(init.body), { ...scope, notes: [{ fen }] });
    return Response.json(snapshot);
  });
  const malformed = JSON.stringify({ ...JSON.parse(pending), notes: [null] });
  for (const stored of [undefined, "{", "{}", "null", malformed, pending]) {
    globalThis.sessionStorage = {
      getItem() {
        if (stored === undefined) throw new Error("Unavailable");
        return stored;
      },
      setItem: assert.fail,
      removeItem: assert.fail,
    };
    await act(() => root.render(createElement(RepertoireNotes, {
      dataset: scope.dataset, selected: { id: scope.repertoire, color: scope.color },
    })));
    const button = text => [...document.querySelectorAll("button")].find(node => node.textContent === text);
    const exportButton = button("Export repertoire PGN");
    assert.ok(exportButton, "export remains available");
    assert.equal(document.querySelectorAll("input").length, 1, "only annotation accepts a file");
    await act(() => exportButton.click());
    const input = document.querySelector("input");
    Object.defineProperty(input, "files", { value: [new Blob(["1.e4 *"])] });
    await act(() => input.dispatchEvent(new window.Event("change", { bubbles: true })));
    assert.deepEqual(requests.splice(0), [
      "/api/openings/mistake-notes?" + new URLSearchParams(scope),
      "/api/openings/mistake-notes/preview",
    ]);
    assert.equal(downloads.length, 2);
    for (const blob of downloads.splice(0)) assert.deepEqual(readMistakes(await blob.text()), [note]);
    assert.equal(Boolean(button("Retry note import")), stored === pending);
    if (stored === pending) {
      let journal = pending;
      globalThis.sessionStorage.getItem = () => journal;
      globalThis.sessionStorage.setItem = (_, value) => { journal = value; };
      globalThis.sessionStorage.removeItem = () => { journal = null; };
      holdExport = true;
      await act(() => exportButton.click());
      const retry = button("Retry note import");
      assert.equal(retry.closest("fieldset")?.hasAttribute("disabled") ?? false, false);
      await act(() => retry.click());
      assert.equal(journal, null, "the import settles without waiting for the download");
      assert.ok(exportSignal.aborted);
      await act(() => delayed.resolve(Response.json(snapshot)));
      assert.equal(downloads.length, 0, "the obsolete export never downloads");
      assert.match(document.body.textContent, /Imported 1 notes/);
    }
    await act(() => root.render(null));
  }
  holdExport = false;
  badPreview = true;
  globalThis.sessionStorage = { getItem: () => null };
  await act(() => root.render(createElement(RepertoireNotes, {
    dataset: scope.dataset, selected: { id: scope.repertoire, color: scope.color },
  })));
  const importFile = document.querySelectorAll("input")[1];
  Object.defineProperty(importFile, "files", { value: [new Blob(["1.e4 {[%tempo_mistake d2d4] New} *"])] });
  await act(() => importFile.dispatchEvent(new window.Event("change", { bubbles: true })));
  assert.match(document.body.textContent, /Mistake note preview unavailable/);
  assert.doesNotMatch(document.body.textContent, /Replace conflicting notes/);
});
