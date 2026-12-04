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
  t.mock.method(globalThis, "fetch", async (path, request) => {
    requests.push({ path, body: JSON.parse(request.body) });
    return Response.json({ command: "confirmed", destination: "base", variant_name: "Ruy Lopez" });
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
    assert.deepEqual(submitted, { draft: intended, command: "confirmed" });
  } finally {
    await act(async () => root.unmount());
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.document;
    delete globalThis.window;
  }
});

test("a lost save followed by an admission failure retries the exact immutable envelope", async t => {
  const { useVariantSave } = await componentModule();
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  const { localStorage, navigator } = Object.getOwnPropertyDescriptors(globalThis);
  const values = new Map();
  Object.defineProperty(globalThis, "localStorage", { configurable: true, value: {
    getItem: key => values.get(key), setItem: (key, value) => values.set(key, value),
    removeItem: key => values.delete(key),
  } });
  Object.defineProperty(globalThis, "navigator", { configurable: true, value: {
    locks: { request: async (_, callback) => callback() },
  } });
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  let result;
  function Journal() {
    result = useVariantSave(() => {});
    return null;
  }
  const root = createRoot(document.querySelector("main"));
  const sent = [];
  const payload = { command: "same-command", draft: { address: {kind: "gap"}, pgn: "e4" } };
  t.mock.method(globalThis, "fetch", async (_, request) => {
    sent.push(JSON.parse(request.body));
    if (sent.length === 1) throw new TypeError("Lost response");
    if (sent.length === 2) return Response.json({ error: "Access denied" }, { status: 403 });
    return Response.json({ command: payload.command });
  });
  try {
    await act(async () => { root.render(createElement(Journal)); });
    await act(async () => { await result.save(payload); });
    assert.deepEqual(result.pending, payload);
    await act(async () => { await result.save(result.pending); });
    assert.deepEqual(result.pending, payload);
    await act(async () => { await result.save(result.pending); });
    assert.equal(result.pending, null);
    assert.deepEqual(sent, [payload, payload, payload]);
  } finally {
    await act(async () => root.unmount());
    for (const [key, descriptor] of Object.entries({localStorage, navigator})) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else delete globalThis[key];
    }
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.document;
    delete globalThis.window;
  }
});
