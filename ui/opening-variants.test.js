import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";

async function componentModule() {
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: fileURLToPath(new URL(".", import.meta.url)),
    entryPoints: ["src/opening_variants.jsx"],
    bundle: true,
    platform: "node",
    format: "cjs",
    external: ["react"],
    write: false,
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  return module.exports;
}

test("variant gap preview names the destination and preserves the exact draft for Save", async t => {
  const { VariantEditor } = await componentModule();
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  const requests = [];
  const intended = {
    address: { kind: "gap", report: "ruy-report", gap: 0 },
    pgn: "1. e4 e5 2. Nf3 d6 3. d4",
  };
  const expected = {
    command: "confirmed", dataset: "dataset-1", address: intended.address,
    draft: "draft-digest", destination: "base",
  };
  t.mock.method(globalThis, "fetch", async (path, request) => {
    requests.push({ path, body: JSON.parse(request.body) });
    return Response.json({ ...expected, variant_name: "Ruy Lopez" });
  });
  const click = label => [...document.querySelectorAll("button")]
    .find(button => button.textContent.trim() === label).click();
  try {
    let submitted;
    await act(async () => {
      root.render(createElement(VariantEditor, {
        gap: { report: "ruy-report", gap: 0 }, initial: intended.pgn, baseName: "Italian",
        variantName: "Ruy Lopez", save: input => { submitted = input; },
      }));
    });
    assert.deepEqual(requests, []);
    await act(async () => click("Preview"));
    assert.deepEqual(requests, [{ path: "/api/coverage/variants/preview", body: intended }]);
    await act(async () => click("Save to Italian · shared by its variants"));
    assert.deepEqual(submitted, { draft: intended, command: "confirmed", expected });
  } finally {
    await act(async () => root.unmount());
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.document;
    delete globalThis.window;
  }
});

test("uncertain, incomplete and denied variant saves retain the command, and only addressed acceptance settles it", async t => {
  const { useVariantSave } = await componentModule();
  const { document, window } = parseHTML("<html><body><main></main><aside></aside></body></html>");
  const { localStorage, navigator } = Object.getOwnPropertyDescriptors(globalThis);
  const values = new Map();
  Object.defineProperty(globalThis, "localStorage", { configurable: true, value: {
    getItem: key => values.get(key), setItem: (key, value) => values.set(key, value),
    removeItem: key => {
      if (key.endsWith("-v1")) assert.ok(values.get(key + ".accepted"));
      values.delete(key);
    },
  } });
  Object.defineProperty(globalThis, "navigator", { configurable: true, value: {
    locks: { request: async (_, callback) => callback() },
  } });
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  let result;
  let observing;
  const accepted = [];
  function Journal({ observer = false }) {
    const journal = useVariantSave(value => accepted.push([observer, value]));
    if (observer) observing = journal;
    else result = journal;
    return null;
  }
  let root = createRoot(document.querySelector("main"));
  const otherTab = createRoot(document.querySelector("aside"));
  const sent = [];
  const request = {
    command: "same-command",
    draft: { address: { kind: "gap", report: "report-1", gap: 0 }, pgn: "1. e4" },
  };
  const expected = {
    command: request.command, address: request.draft.address, dataset: "dataset-1",
    draft: "draft-digest", destination: "base",
  };
  const payload = { ...request, expected };
  t.mock.method(globalThis, "fetch", async (_, request) => {
    sent.push(JSON.parse(request.body));
    if (sent.length === 1) throw new TypeError("Lost response");
    if (sent.length === 2) return Response.json({ error: "Access denied" }, { status: 403 });
    if (sent.length === 3) return Response.json({ command: payload.command });
    if (sent.length === 4) return Response.json({ ...expected, destination: "variant" });
    if (sent.length === 5) return Response.json({ ...expected, address: { ...expected.address, gap: 1 } });
    return Response.json(expected);
  });
  try {
    await act(async () => {
      root.render(createElement(Journal));
      otherTab.render(createElement(Journal, { observer: true }));
    });
    await act(async () => { await result.save(payload); });
    assert.deepEqual(result.pending, payload);
    assert.deepEqual(observing.pending, payload);
    for (let delivery = 2; delivery <= 5; delivery++) {
      await act(async () => { await result.save(result.pending); });
      assert.deepEqual(result.pending, payload, `delivery ${delivery} must retain exact request`);
      assert.deepEqual(accepted, []);
    }
    await act(async () => { await result.save(result.pending); });
    assert.equal(result.pending, null);
    assert.equal(observing.pending, null);
    assert.match(observing.notice, /Saved/);
    assert.deepEqual(accepted, [[false, true], [true, true]]);
    assert.ok(sent.every(item => JSON.stringify(item) === JSON.stringify({ draft: request.draft, command: request.command })));
    assert.equal(sent.length, 6);

    await act(async () => { root.unmount(); });
    root = createRoot(document.querySelector("main"));
    await act(async () => { root.render(createElement(Journal)); });
    assert.match(result.notice, /Saved/);
    assert.equal(result.pending, null);
    await act(async () => { await result.save(payload); });
    assert.equal(sent.length, 6, "reload and retry of a known acceptance send no new Save");
  } finally {
    await act(async () => { root.unmount(); otherTab.unmount(); });
    for (const [key, descriptor] of Object.entries({ localStorage, navigator })) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else delete globalThis[key];
    }
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.document;
    delete globalThis.window;
  }
});

test("a pending Stockfish comparison leaves Save available and its late reply cannot change the editor", async t => {
  const { VariantEditor } = await componentModule();
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  const override = { base: "italian", color: "white", variant: "ruy" };
  const draft = {
    address: { kind: "override", ...override, ply: 4 },
    pgn: "1. e4 e5 2. Nf3 Nc6 3. Bb5",
  };
  const requests = [];
  let submitted;
  let comparisonSignal;
  let resolveComparison;
  const comparison = new Promise(resolve => { resolveComparison = resolve; });
  t.mock.method(globalThis, "fetch", async (path, request) => {
    requests.push({ path, body: JSON.parse(request.body) });
    if (path.endsWith("/compare")) {
      comparisonSignal = request.signal;
      return comparison;
    }
    return Response.json({
      command: "confirmed", address: draft.address, dataset: "dataset-1", draft: "draft-digest",
      destination: "variant", variant_name: "Ruy Lopez", comparison: true,
    });
  });
  const button = label => [...document.querySelectorAll("button")]
    .find(element => element.textContent.trim() === label);
  try {
    await act(async () => {
      root.render(createElement(VariantEditor, {
        override, initial: draft.pgn, baseName: "Italian", variantName: "Ruy Lopez",
        save: input => { submitted = input; },
      }));
    });
    await act(async () => {
      const select = document.querySelector("select");
      select.querySelector('option[value="4"]').selected = true;
      select.dispatchEvent(new window.Event("change", { bubbles: true }));
    });
    await act(async () => button("Preview").click());
    await act(async () => button("Compare with Stockfish").click());
    assert.equal(comparisonSignal.aborted, false);
    const save = button("Save to Ruy Lopez");
    assert.equal(save.closest("fieldset").hasAttribute("disabled"), false);
    assert.equal(save.hasAttribute("disabled"), false);
    await act(async () => save.click());
    assert.deepEqual(submitted, {
      draft, command: "confirmed", expected: {
        command: "confirmed", address: draft.address, dataset: "dataset-1", draft: "draft-digest",
        destination: "variant",
      },
    });
    assert.equal(comparisonSignal.aborted, true);
    await act(async () => resolveComparison(Response.json({ evaluation: { status: "unavailable" } })));
    assert.doesNotMatch(document.body.textContent, /Stockfish is unavailable/);
    assert.deepEqual(requests, [
      { path: "/api/coverage/variants/preview", body: draft },
      { path: "/api/coverage/variants/compare", body: draft },
    ]);
  } finally {
    await act(async () => root.unmount());
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.document;
    delete globalThis.window;
  }
});
