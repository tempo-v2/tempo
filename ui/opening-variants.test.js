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
        variantName: "Ruy Lopez", dataset: "dataset-1", save: input => { submitted = input; },
      }));
    });
    assert.deepEqual(requests, []);
    await act(async () => click("Preview"));
    assert.deepEqual(requests, [{ path: "/api/coverage/variants/preview", body: intended }]);
    assert.doesNotMatch(document.body.textContent, /then uses the shared continuation/);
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
      if (key.includes("-v1:") && !key.endsWith(".accepted")) assert.ok(values.get(key + ".accepted"));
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
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (path === "/api/context") return Response.json({ dataset: expected.dataset });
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
    assert.ok(sent.every(item => JSON.stringify(item) === JSON.stringify({ draft: request.draft, command: request.command, dataset: expected.dataset })));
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

test("Stockfish comparison is bound to its preview and leaves Save available", async t => {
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
  const pendingComparisons = [];
  let compared = 0;
  const comparisonReply = { command: "confirmed", dataset: "dataset-1", evaluation: { status: "unavailable" } };
  t.mock.method(globalThis, "fetch", async (path, request) => {
    requests.push({ path, body: JSON.parse(request.body) });
    if (path.endsWith("/compare")) {
      compared++;
      if (compared === 1) return Response.json({ ...comparisonReply, command: "different-preview" });
      if (compared === 2) return Response.json({ ...comparisonReply, dataset: "different-dataset" });
      if (compared === 3) return Response.json({ code: "stale_gap", error: "Run Preview again." }, { status: 409 });
      return new Promise(resolve => pendingComparisons.push({ resolve, signal: request.signal }));
    }
    return Response.json({
      command: "confirmed", address: draft.address, dataset: "dataset-1", draft: "draft-digest",
      destination: "variant", variant_name: "Ruy Lopez", comparison: true, shared_reentry: true,
    });
  });
  const button = label => [...document.querySelectorAll("button")]
    .find(element => element.textContent.trim() === label);
  const render = dataset => root.render(createElement(VariantEditor, {
    override, initial: draft.pgn, baseName: "Italian", variantName: "Ruy Lopez", dataset,
    save: input => { submitted = input; },
  }));
  try {
    await act(async () => render(undefined));
    await act(async () => {
      const select = document.querySelector("select");
      select.querySelector('option[value="4"]').selected = true;
      select.dispatchEvent(new window.Event("change", { bubbles: true }));
    });
    await act(async () => button("Preview").click());
    assert.match(document.body.textContent, /then uses the shared continuation/);
    await act(async () => button("Compare with Stockfish").click());
    const authorizedComparison = { draft, command: "confirmed", dataset: "dataset-1" };
    assert.deepEqual(requests.at(-1).body, authorizedComparison);
    assert.match(document.body.textContent, /Comparison no longer matches this preview/);
    assert.doesNotMatch(document.body.textContent, /Stockfish is unavailable/);
    assert.equal(button("Save to Ruy Lopez").hasAttribute("disabled"), true, "Save waits for the dataset");
    await act(async () => render("dataset-1"));
    await act(async () => button("Compare with Stockfish").click());
    assert.match(document.body.textContent, /Comparison no longer matches this preview/);
    assert.doesNotMatch(document.body.textContent, /Stockfish is unavailable/);
    await act(async () => button("Compare with Stockfish").click());
    assert.match(document.body.textContent, /Run Preview again/);
    assert.equal(button("Save to Ruy Lopez").hasAttribute("disabled"), false);

    await act(async () => button("Compare with Stockfish").click());
    assert.equal(pendingComparisons[0].signal.aborted, false);
    await act(async () => render("other-dataset"));
    assert.equal(button("Compare with Stockfish").hasAttribute("disabled"), true);
    assert.equal(pendingComparisons[0].signal.aborted, true);
    await act(async () => pendingComparisons[0].resolve(Response.json(comparisonReply)));
    assert.doesNotMatch(document.body.textContent, /Stockfish is unavailable/);

    await act(async () => render("dataset-1"));
    await act(async () => button("Compare with Stockfish").click());
    assert.equal(pendingComparisons[1].signal.aborted, false);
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
    assert.equal(pendingComparisons[1].signal.aborted, true);
    await act(async () => pendingComparisons[1].resolve(Response.json(comparisonReply)));
    assert.doesNotMatch(document.body.textContent, /Stockfish is unavailable/);
    assert.deepEqual(requests, [
      { path: "/api/coverage/variants/preview", body: draft },
      ...Array.from({ length: 5 }, () => ({ path: "/api/coverage/variants/compare", body: authorizedComparison })),
    ]);
  } finally {
    await act(async () => root.unmount());
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.document;
    delete globalThis.window;
  }
});

test("variant recovery waits for active dataset and preserves a different dataset's pending Save", async t => {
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
  let hidden = false;
  Object.defineProperty(document, "hidden", { get: () => hidden });
  let result;
  const observed = [];
  function Journal() {
    result = useVariantSave(value => observed.push(value));
    return null;
  }
  const root = createRoot(document.querySelector("main"));
  const sent = [];
  const draft = { address: { kind: "gap", report: "report-1", gap: 0 }, pgn: "1. e4" };
  const expected = { command: "accepted-a", address: draft.address, dataset: "A", draft: "digest", destination: "base" };
  const payload = { draft, command: expected.command, expected };
  let dataset = "A";
  let releaseInitialContext;
  const initialContext = new Promise(resolve => { releaseInitialContext = resolve; });
  let firstContext = true;
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (path === "/api/context") {
      if (firstContext) {
        firstContext = false;
        return initialContext;
      }
      return Response.json({ dataset });
    }
    sent.push(JSON.parse(request.body));
    if (sent.length === 1) throw new TypeError("Lost response");
    if (dataset !== "A") return Response.json({ code: "variant_dataset_changed" }, { status: 409 });
    return Response.json(expected);
  });
  const changeVisibility = async value => {
    await act(async () => {
      hidden = value;
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
  };

  try {
    await act(async () => { root.render(createElement(Journal)); });
    await act(async () => { await result.save(payload); });
    assert.deepEqual(sent, [], "a save waits for confirmed context");
    await act(async () => { releaseInitialContext(Response.json({ dataset })); });
    assert.equal(result.dataset, "A");
    await act(async () => { await result.save(payload); });
    assert.deepEqual(result.pending, payload);
    const [pendingKey] = values.keys();

    // The server can change datasets before this tab sees a fresh context.
    dataset = "B";
    await act(async () => { await result.save(result.pending); });
    assert.equal(result.dataset, "B");
    assert.equal(result.pending, null);
    assert.equal(result.notice, null);
    assert.deepEqual(JSON.parse(values.get(pendingKey)), payload);
    assert.deepEqual(observed, []);
    await act(async () => { await result.save(payload); });
    assert.equal(sent.length, 2, "dataset B must not send A's pending command");

    await changeVisibility(true);
    dataset = "A";
    await changeVisibility(false);
    assert.equal(result.dataset, "A");
    assert.deepEqual(result.pending, payload);
    await act(async () => { await result.save(result.pending); });
    assert.equal(result.pending, null);
    assert.match(result.notice, /Saved/);
    assert.deepEqual(observed, [true]);
    assert.deepEqual(sent, Array.from({ length: 3 }, () => ({ draft, command: expected.command, dataset: "A" })));

    await changeVisibility(true);
    dataset = "B";
    await changeVisibility(false);
    assert.equal(result.dataset, "B");
    assert.equal(result.notice, null, "dataset B must not display A's accepted Save");
    assert.equal(sent.length, 3);
  } finally {
    await act(async () => root.unmount());
    for (const [key, descriptor] of Object.entries({ localStorage, navigator })) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else delete globalThis[key];
    }
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.document;
    delete globalThis.window;
  }
});

test("saved replacement listing offers explicit retry after temporary unavailability", async t => {
  const { VariantReplacements } = await componentModule();
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  let reads = 0;
  t.mock.method(globalThis, "fetch", async (path, request) => {
    assert.equal(path, "/api/coverage/variants/ruy");
    assert.equal(request.method, undefined);
    if (++reads === 1) return Response.json({ error: "Temporarily unavailable" }, { status: 503 });
    return Response.json({ replacements: [{ position: "pos", movement: "Bb5", route: { moves: [] }, ply: 0 }] });
  });
  try {
    await act(async () => {
      root.render(createElement(VariantReplacements, {
        address: { base: "italian", color: "white", variant: "ruy" }, dataset: "A",
        save: () => assert.fail("listing must not save"),
      }));
    });
    assert.equal(reads, 1);
    const retry = [...document.querySelectorAll("button")]
      .find(button => button.textContent === "Retry saved replacement moves");
    await act(async () => retry.click());
    assert.equal(reads, 2);
    assert.match(document.body.textContent, /Bb5/);
    assert.doesNotMatch(document.body.textContent, /Retry saved replacement moves/);
  } finally {
    await act(async () => root.unmount());
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.document;
    delete globalThis.window;
  }
});

test("variant Create binds the active dataset and ignores late acceptance after a switch", async t => {
  const { VariantPicker } = await componentModule();
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  const book = { id: "same-base", color: "white" };
  const sent = [];
  const selected = [];
  let contextReloads = 0;
  let release;
  const held = new Promise(resolve => { release = resolve; });
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (request.method !== "POST") return Response.json({ variants: [] });
    assert.equal(path, "/api/coverage/variants");
    sent.push(JSON.parse(request.body));
    if (sent.length === 1) return Response.json({ code: "variant_dataset_changed" }, { status: 409 });
    if (sent.length === 2) return held;
    if (sent.length === 3) return Response.json({ id: "wrong", dataset: "A", name: "Ruy Lopez" });
    return Response.json({ id: "right", dataset: "B", name: "Ruy Lopez" });
  });
  const render = dataset => root.render(createElement(VariantPicker, {
    dataset, book, variant: "", onSelect: id => selected.push(id),
    retryContext: () => { contextReloads++; },
  }));
  const createButton = () => [...document.querySelectorAll("button")]
    .find(button => button.textContent === "Create linked variant");
  try {
    await act(async () => render("A"));
    await act(async () => {
      const input = document.querySelector("input");
      input.value = "Ruy Lopez";
      input.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    assert.equal(createButton().disabled, false);
    await act(async () => createButton().click());
    assert.deepEqual(sent[0], { base: "same-base", color: "white", name: "Ruy Lopez", dataset: "A" });
    assert.equal(contextReloads, 1);
    assert.deepEqual(selected, []);

    await act(async () => createButton().click());
    await act(async () => render("B"));
    await act(async () => release(Response.json({ id: "late", dataset: "A", name: "Ruy Lopez" })));
    assert.deepEqual(selected, []);

    await act(async () => createButton().click());
    assert.deepEqual(selected, []);
    assert.match(document.body.textContent, /Create acknowledgement was incomplete/);
    await act(async () => createButton().click());
    assert.deepEqual(selected, ["right"]);
    assert.deepEqual(sent.map(body => body.dataset), ["A", "A", "B", "B"]);
  } finally {
    await act(async () => root.unmount());
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.document;
    delete globalThis.window;
  }
});
