import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";

async function studyChanged() {
  const sender = new BroadcastChannel("tempo-opening-disclosure");
  const receiver = new BroadcastChannel("tempo-opening-disclosure");
  try {
    await act(async () => {
      const received = new Promise(resolve => { receiver.onmessage = resolve; });
      sender.postMessage(null);
      await received;
    });
  } finally { sender.close(); receiver.close(); }
}

async function componentModule(source = 'export * from "./src/opening_variants.jsx";') {
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: fileURLToPath(new URL(".", import.meta.url)),
    stdin: { contents: source, resolveDir: fileURLToPath(new URL(".", import.meta.url)) },
    bundle: true,
    platform: "node",
    format: "cjs",
    external: ["react", "react-dom"],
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
    assert.deepEqual(requests, [{ path: "/api/coverage/variants/preview", body: { ...intended, dataset: expected.dataset } }]);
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

for (const metadataMode of ["normal", "denied", "combined quota"]) test("uncertain, incomplete and denied variant saves retain the command, and only addressed acceptance settles it" + (metadataMode === "normal" ? "" : ` despite ${metadataMode} draft fingerprint storage`), async t => {
  const { useVariantSave } = await componentModule();
  const { document, window } = parseHTML("<html><body><main></main><aside></aside></body></html>");
  const { localStorage, navigator } = Object.getOwnPropertyDescriptors(globalThis);
  const values = new Map();
  if (metadataMode === "combined quota") values.set("tempo-lean-variant-save-v1:dataset-1.accepted.draft", JSON.stringify({ command: "old-command", digest: "old-digest" }));
  let metadataAttempts = 0;
  Object.defineProperty(globalThis, "localStorage", { configurable: true, value: {
    getItem: key => values.get(key), setItem: (key, value) => {
      if (key.endsWith(".accepted.draft")) {
        metadataAttempts++;
        if (metadataMode === "denied" || (metadataMode === "combined quota" && values.has(key.slice(0, -6)))) {
          throw new Error("Draft fingerprint storage unavailable");
        }
      }
      if (metadataMode === "combined quota" && key.endsWith(".accepted") && values.has(key + ".draft")) {
        throw new Error("Accepted receipt no longer fits alongside optional fingerprint");
      }
      values.set(key, value);
    },
    removeItem: key => {
      if (key.includes("-v1:") && !key.endsWith(".accepted") && !key.endsWith(".accepted.draft")) assert.ok(values.get(key + ".accepted"));
      values.delete(key);
    },
  } });
  Object.defineProperty(globalThis, "navigator", { configurable: true, value: {
    locks: { request: async (_, options, callback) => callback({}) },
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
  const armTimer = globalThis.setTimeout;
  t.mock.method(globalThis, "setTimeout", (callback, delay, ...args) => armTimer(callback, delay === 15000 ? 10 : delay, ...args));
  let finishTimedOutResponse;
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (path === "/api/context") return Response.json({ dataset: expected.dataset });
    sent.push(JSON.parse(request.body));
    if (sent.length === 1) return { ok: true, json: () => new Promise(resolve => { finishTimedOutResponse = resolve; }) };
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
    assert.match(result.notice, /outcome is unknown/);
    assert.equal(result.saving, false);
    await act(async () => { root.unmount(); });
    root = createRoot(document.querySelector("main"));
    await act(async () => { root.render(createElement(Journal)); });
    assert.deepEqual(result.pending, payload, "a remount preserves the exact timed-out command");
    await act(async () => { finishTimedOutResponse(expected); });
    assert.deepEqual(result.pending, payload, "late response cannot settle after timeout");
    for (let delivery = 2; delivery <= 5; delivery++) {
      await act(async () => { await result.save(result.pending); });
      assert.deepEqual(result.pending, payload, `delivery ${delivery} must retain exact request`);
      assert.deepEqual(accepted, []);
    }
    await act(async () => { await result.save(result.pending); });
    assert.equal(result.pending, null);
    assert.equal(observing.pending, null);
    assert.match(observing.notice, /Saved/);
    assert.deepEqual(accepted.sort(([observer], [other]) => observer - other), [[false, expected], [true, expected]]);
    const acceptedJournal = JSON.parse(values.get("tempo-lean-variant-save-v1:dataset-1.accepted"));
    const metadata = JSON.parse(values.get("tempo-lean-variant-save-v1:dataset-1.accepted.draft") ?? "null");
    assert.equal(metadataAttempts, 1);
    if (metadataMode !== "normal") {
      assert.equal(metadata, null);
      assert.equal(result.readAccepted(expected.dataset, expected.address).draftDigest, null);
    } else {
      assert.equal(metadata.command, expected.command);
      assert.match(metadata.digest, /^[0-9a-f]{64}$/);
    }
    assert.deepEqual(acceptedJournal, expected);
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
  const armTimer = globalThis.setTimeout;
  let expireComparison;
  t.mock.method(globalThis, "setTimeout", (callback, delay, ...args) => {
    if (delay === 7000) expireComparison = callback;
    return armTimer(callback, delay, ...args);
  });
  let previews = 0;
  t.mock.method(globalThis, "fetch", async (path, request) => {
    requests.push({ path, body: JSON.parse(request.body) });
    if (path.endsWith("/compare")) {
      compared++;
      if (compared === 1) return Response.json({ ...comparisonReply, command: "different-preview" });
      if (compared === 2) return Response.json({ ...comparisonReply, dataset: "different-dataset" });
      if (compared === 3) return Response.json({ code: "stale_gap", error: "Run Preview again." }, { status: 409 });
      if (compared === 7) return Response.json({ code: "opening_answer_withheld", error: "Reply hidden during Study." }, { status: 409 });
      if (compared === 8) return Response.json({ ...comparisonReply, notation: { f1b5: "Bb5" },
        evaluation: { status: "evaluated", lines: [{ first_move: "f1b5", score: {white: 10}, variation: ["f1b5", "a7a6"] }] } });
      if (compared === 4) {
        return { ok: true, json: () => new Promise(resolve => pendingComparisons.push({ resolve, signal: request.signal })) };
      }
      return new Promise(resolve => pendingComparisons.push({ resolve, signal: request.signal }));
    }
    if (++previews === 1) return Response.json({
      command: "foreign", address: draft.address, dataset: "other-dataset", draft: "draft-digest",
      destination: "variant", variant_name: "Other profile override", comparison: true, moves: ["c4", "d4"],
    });
    return Response.json({
      command: "confirmed", address: draft.address, dataset: "dataset-1", draft: "draft-digest",
      destination: "variant", variant_name: "Ruy Lopez", comparison: true, shared_reentry: true,
      moves: ["Bc4", "Bb5"],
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
    assert.equal(button("Preview").disabled, true, "Preview waits for the active dataset");
    await act(async () => button("Preview").click());
    assert.deepEqual(requests, []);
    await act(async () => render("dataset-1"));
    await act(async () => button("Preview").click());
    assert.deepEqual(requests.at(-1).body, { ...draft, dataset: "dataset-1" });
    assert.match(document.body.textContent, /Preview belongs to another Tempo profile/);
    assert.doesNotMatch(document.body.textContent, /Other profile override|Save to/);
    assert.equal(Boolean(button("Compare with Stockfish")), false);
    await act(async () => button("Preview").click());
    assert.match(document.body.textContent, /then uses the shared continuation/);
    await act(async () => button("Compare with Stockfish").click());
    const authorizedComparison = { draft, command: "confirmed", dataset: "dataset-1" };
    assert.deepEqual(requests.at(-1).body, authorizedComparison);
    assert.match(document.body.textContent, /Comparison no longer matches this preview/);
    assert.doesNotMatch(document.body.textContent, /Stockfish is unavailable/);
    await act(async () => button("Compare with Stockfish").click());
    assert.match(document.body.textContent, /Comparison no longer matches this preview/);
    assert.doesNotMatch(document.body.textContent, /Stockfish is unavailable/);
    await act(async () => button("Compare with Stockfish").click());
    assert.match(document.body.textContent, /Run Preview again/);
    assert.equal(button("Save to Ruy Lopez").hasAttribute("disabled"), false);

    await act(async () => button("Compare with Stockfish").click());
    assert.equal(pendingComparisons[0].signal.aborted, false);
    await act(async () => expireComparison());
    assert.equal(pendingComparisons[0].signal.aborted, true);
    assert.match(document.body.textContent, /timed out/);
    assert.equal(button("Save to Ruy Lopez").hasAttribute("disabled"), false);
    await act(async () => pendingComparisons[0].resolve(comparisonReply));
    assert.doesNotMatch(document.body.textContent, /Stockfish is unavailable/);
    await act(async () => button("Compare with Stockfish").click());
    await act(async () => render("other-dataset"));
    assert.equal(Boolean(button("Compare with Stockfish")), false);
    assert.equal(Boolean(button("Save to Ruy Lopez")), false);
    assert.equal(pendingComparisons[1].signal.aborted, true);
    await act(async () => pendingComparisons[1].resolve(Response.json(comparisonReply)));
    assert.doesNotMatch(document.body.textContent, /Stockfish is unavailable/);

    await act(async () => render("dataset-1"));
    assert.equal(Boolean(button("Save to Ruy Lopez")), false, "return needs a fresh scoped preview");
    await act(async () => button("Preview").click());
    await act(async () => button("Compare with Stockfish").click());
    assert.equal(pendingComparisons[2].signal.aborted, false);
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
    assert.equal(pendingComparisons[2].signal.aborted, true);
    await act(async () => pendingComparisons[2].resolve(Response.json(comparisonReply)));
    assert.doesNotMatch(document.body.textContent, /Stockfish is unavailable/);
    assert.deepEqual(requests.filter(request => request.path.endsWith("/preview")).map(request => request.body),
      Array.from({ length: 3 }, () => ({ ...draft, dataset: "dataset-1" })));
    assert.deepEqual(requests.filter(request => request.path.endsWith("/compare")).map(request => request.body),
      Array.from({ length: 6 }, () => authorizedComparison));
    await act(async () => button("Preview").click());
    assert.match(document.body.textContent, /Italian plays Bc4/);
    await act(async () => button("Compare with Stockfish").click());
    assert.match(document.body.textContent, /Reply hidden during Study/);
    assert.doesNotMatch(document.body.textContent, /Italian plays Bc4|Ruy Lopez plays Bb5/);
    assert.equal(button("Save to Ruy Lopez"), undefined);

    await act(async () => button("Preview").click());
    await act(async () => button("Compare with Stockfish").click());
    assert.match(document.body.textContent, /f1b5 a7a6/);
    const sent = submitted;
    await studyChanged();
    assert.doesNotMatch(document.body.textContent, /f1b5 a7a6|Italian plays Bc4/);
    assert.equal(button("Save to Ruy Lopez"), undefined);
    assert.equal(compared, 8, "a disclosure hint never starts Stockfish");
    await act(async () => button("Preview").click());
    assert.deepEqual(requests.at(-1).body, { ...draft, dataset: "dataset-1" });
    await act(async () => button("Compare with Stockfish").click());
    await studyChanged();
    assert.ok(pendingComparisons[3].signal.aborted);
    await act(async () => pendingComparisons[3].resolve(Response.json(comparisonReply)));
    assert.doesNotMatch(document.body.textContent, /Stockfish is unavailable|Italian plays Bc4/);
    assert.equal(submitted, sent, "no repeat delivery of the earlier Save");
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
    locks: { request: async (_, options, callback) => callback({}) },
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
    if (sent.length === 3) return Response.json({ error: "Request rejected" }, { status: 400 });
    if (sent.length === 4) return Response.json({ code: "stale_gap", error: "Stale" }, { status: 409 });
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
    assert.deepEqual(result.pending, payload, "a generic rejection cannot settle an ambiguous command");
    await act(async () => { await result.save(result.pending); });
    assert.deepEqual(result.pending, payload, "a stale response cannot settle a concurrent delivery");
    await act(async () => { await result.save(result.pending); });
    assert.equal(result.pending, null);
    assert.match(result.notice, /Saved/);
    assert.deepEqual(observed, [expected]);
    assert.deepEqual(sent, Array.from({ length: 5 }, () => ({ draft, command: expected.command, dataset: "A" })));

    await changeVisibility(true);
    dataset = "B";
    await changeVisibility(false);
    assert.equal(result.dataset, "B");
    assert.equal(result.notice, null, "dataset B must not display A's accepted Save");
    assert.equal(sent.length, 5);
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
    assert.equal(path, "/api/coverage/variants/ruy?dataset=A");
    assert.equal(request.method, undefined);
    if (++reads === 1) return Response.json({ error: "Temporarily unavailable" }, { status: 503 });
    return Response.json({ dataset: "A", withheld: true, replacements: [
      { position: "pos", movement: "Bb5", alternate: "f1b5", route: { moves: [] }, ply: 0 },
    ] });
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
    assert.match(document.body.textContent, /Some replacement moves are hidden during your active Study exercise/);
    assert.doesNotMatch(document.body.textContent, /Retry saved replacement moves/);
  } finally {
    await act(async () => root.unmount());
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.document;
    delete globalThis.window;
  }
});

test("variant Create binds the active dataset and ignores late acceptance after a switch", async t => {
  const { VariantPicker, useVariantChoices } = await componentModule();
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  const book = { id: "same-base", color: "white" };
  const sent = [];
  const selected = [];
  let contextReloads = 0;
  let activeDataset = "A";
  let release;
  const held = new Promise(resolve => { release = resolve; });
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (request.method !== "POST") {
      assert.equal(path, "/api/coverage/variants/same-base/white?dataset=" + activeDataset);
      return Response.json({ dataset: activeDataset, variants: [] });
    }
    assert.equal(path, "/api/coverage/variants");
    sent.push(JSON.parse(request.body));
    if (sent.length === 1) return Response.json({ code: "variant_dataset_changed" }, { status: 409 });
    if (sent.length === 2) return held;
    if (sent.length === 3) return Response.json({ id: "wrong", dataset: "A", name: "Ruy Lopez" });
    return Response.json({ id: "right", dataset: "B", name: "Ruy Lopez" });
  });
  function Picker({ dataset }) {
    const choices = useVariantChoices(book, dataset);
    return createElement(VariantPicker, {
      dataset, book, choices, variant: "", onSelect: id => selected.push(id),
      retryContext: () => { contextReloads++; },
    });
  }
  const render = dataset => {
    activeDataset = dataset;
    root.render(createElement(Picker, { dataset }));
  };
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
    assert.equal(createButton().disabled, false, "a held Create in A cannot disable B");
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

test("an unresolved variant Save leaves mounted base Coverage navigation and review available", async t => {
  const { Gaps, Notifications } = await componentModule(`
    export { Gaps } from "./src/gaps.jsx";
    export { Notifications } from "./src/notifications.jsx";
  `);
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  window.HTMLElement.prototype.scrollIntoView = () => {};
  const globals = {
    window, document, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ getPropertyValue: () => "" }),
    ResizeObserver: class { observe() {} disconnect() {} },
  };
  const previous = Object.getOwnPropertyDescriptors(globalThis);
  Object.assign(globalThis, globals);
  const storage = "tempo-lean-gap-draft-v1:A";
  const pendingKey = "tempo-lean-variant-save-v1:A";
  const draft = { address: { kind: "gap", report: "variant-report", gap: 0 }, pgn: "1. e4" };
  const pending = {
    command: "unresolved",
    draft,
    expected: { command: "unresolved", dataset: "A", address: draft.address, draft: "digest", destination: "variant" },
  };
  const values = new Map([
    [storage, JSON.stringify({ book: "italian/white", variant: "ruy", variantDataset: "A", report: "variant-report", index: 0 })],
    [pendingKey, JSON.stringify(pending)],
  ]);
  Object.defineProperty(globalThis, "localStorage", { configurable: true, value: {
    getItem: key => values.get(key) ?? null, setItem: (key, value) => values.set(key, value),
    removeItem: key => values.delete(key),
  } });
  Object.defineProperty(globalThis, "navigator", { configurable: true, value: {
    locks: { request: async (_, options, callback) => callback({}) },
  } });
  const requests = [];
  const startingFen = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
  const gapFen = "rnbqkbnr/pppp1ppp/8/4p3/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2";
  const report = (id, repertoire, variant) => ({
    id, dataset: "A", disclosure_basis: "fixture-basis", scan: { repertoire, color: "white", variant, through: 10, route: { fen: startingFen, moves: [] } },
    model: "Test", authored: 0, ended: 0, unresolved: 1, conflict: 0, stale: false,
    total: 1, gaps: [{ fen: gapFen, moves: ["e2e4", "e7e5"], probability: 1 }],
  });
  t.mock.method(globalThis, "fetch", async (path, request) => {
    const body = request?.body ? JSON.parse(request.body) : null;
    requests.push({ path, body });
    switch (path) {
      case "/api/context": return Response.json({ dataset: "A" });
      case "/api/openings/repertoires?dataset=A":
        return Response.json([
          { id: "italian", color: "white", example_line: "Italian", name_revision: 1 },
          { id: "french", color: "white", example_line: "French", name_revision: 1 },
        ]);
      case "/api/coverage/variants/italian/white?dataset=A": return Response.json({ dataset: "A", variants: [{ id: "ruy", name: "Ruy" }] });
      case "/api/coverage/variants/french/white?dataset=A":
        return Response.json({ dataset: "A", variants: [{ id: "french-variant", name: "French variant" }] });
      case "/api/coverage/variants/french-variant?dataset=A":
        return Response.json({ dataset: "A", replacements: [{ position: "pos", movement: "e4", alternate: "e2e4", route: { moves: [] }, ply: 0 }] });
      case "/api/coverage/variant-report/gaps": return Response.json(report("variant-report", "italian", "ruy"));
      case "/api/coverage/base-report/gaps": return Response.json(report("base-report", "french", null));
      case "/api/coverage/base-report/studied": return Response.json({ id: "base-report", studied: 0 });
      case "/api/coverage/variants/save": return Response.json({ error: "Writer unavailable" }, { status: 503 });
      case "/api/coverage/variants/preview":
        return Response.json({ ...pending.expected, command: "second-save", address: body.address, variant_name: "Ruy", removes: 1 });
      case "/api/coverage": return Response.json({ id: "base-report" });
      case "/api/openings/similar-moves": return Response.json({ status: "unavailable" });
      default: assert.fail("unexpected request " + path);
    }
  });
  const root = createRoot(document.querySelector("main"));
  const button = title => [...document.querySelectorAll("button")].find(element => element.textContent.trim() === title);
  const click = async title => act(async () => {
    const element = button(title);
    assert.ok(element && !element.disabled && !element.closest("fieldset[disabled]"), title);
    element.click();
  });

  try {
    await act(async () => root.render(createElement(Notifications, null, createElement(Gaps, { onDurableDenial: { current: null } }))));
    await click("Retry same variant save");
    assert.match(document.body.textContent, /Writer unavailable/);
    assert.deepEqual(JSON.parse(values.get(pendingKey)), pending);
    assert.deepEqual(requests.filter(request => request.path === "/api/coverage/variants/save"), [
      { path: "/api/coverage/variants/save", body: { draft, command: "unresolved", dataset: "A" } },
    ]);
    await click("Preview");
    assert.equal(button("Save to Ruy").disabled, true, "only conflicting variant Save is blocked");

    await click("Back to list");
    const repertoire = document.querySelector('option[value="french/white"]').closest("select");
    assert.equal(repertoire.disabled, false);
    await act(async () => {
      repertoire.querySelector('option[value="french/white"]').selected = true;
      repertoire.dispatchEvent(new window.Event("change", { bubbles: true }));
    });
    await click("Scan repertoire");
    assert.ok(requests.some(({ path, body }) => path === "/api/coverage" && body.repertoire === "french" && !body.variant && body.dataset === "A"));
    assert.match(document.querySelector("h3").textContent, /French/);
    await click("Work on next gap");
    await act(async () => new Promise(resolve => setTimeout(resolve, 160)));
    assert.ok(requests.some(({ path, body }) => path === "/api/openings/similar-moves" && body.repertoire_id === "french"));
    assert.equal(button("Retry Similar moves").disabled, false);
    assert.deepEqual(JSON.parse(values.get(pendingKey)), pending);

    const baseCommand = { command: "base-apply", report: "base-report", dataset: "A" };
    await act(async () => {
      const key = storage + ".apply";
      values.set(key, JSON.stringify(baseCommand));
      const event = new window.Event("storage");
      Object.defineProperty(event, "key", { value: key });
      window.dispatchEvent(event);
    });
    assert.equal(button("Scan repertoire").disabled, true, "base journal keeps its original controls fenced");
    const variant = document.querySelector('option[value="french-variant"]').closest("select");
    assert.equal(variant.disabled, false);
    assert.equal(variant.closest("fieldset").hasAttribute("disabled"), false);
    await act(async () => {
      variant.querySelector('option[value="french-variant"]').selected = true;
      variant.dispatchEvent(new window.Event("change", { bubbles: true }));
    });
    await click("Edit variant");
    await click("Review removal");
    assert.ok(requests.some(({ path, body }) => path === "/api/coverage/variants/preview" && body.address.kind === "remove"));
    assert.equal(button("Confirm removal").disabled, true, "another variant mutation remains fenced");
    assert.deepEqual(JSON.parse(values.get(storage + ".apply")), baseCommand);
    assert.deepEqual(JSON.parse(values.get(pendingKey)), pending);
  } finally {
    await act(async () => root.unmount());
    for (const key of [...Object.keys(globals), "localStorage", "navigator"]) {
      if (previous[key]) Object.defineProperty(globalThis, key, previous[key]);
      else delete globalThis[key];
    }
  }
});

test("variant removal confirmation stays pinned to the displayed move across dataset changes", async t => {
  const { VariantReplacements } = await componentModule();
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  const address = { base: "same-book", color: "white", variant: "same-id" };
  const row = (movement, alternate) => ({ position: "same-position", movement, alternate, route: { moves: [] }, ply: 0 });
  const a = row("Bb5", "f1b5");
  const b = row("d4", "d2d4");
  let reads = 0;
  let release;
  const held = new Promise(resolve => { release = resolve; });
  const posts = [];
  const saves = [];
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (request.method !== "POST") {
      reads++;
      assert.equal(path, "/api/coverage/variants/same-id?dataset=" + (reads === 1 ? "A" : "B"));
      if (reads === 1) return Response.json({ dataset: "A", replacements: [a] });
      if (reads === 2) return held;
      if (reads === 4) return Response.json({ dataset: "B", withheld: true, replacements: [] });
      return Response.json({ dataset: "B", replacements: [b] });
    }
    assert.equal(path, "/api/coverage/variants/preview");
    const draft = JSON.parse(request.body);
    posts.push(draft.address);
    const echoed = posts.length === 2 ? { ...draft.address, alternate: a.alternate } : draft.address;
    return Response.json({
      command: "removal-" + posts.length, dataset: draft.address.dataset, address: echoed,
      draft: "draft-digest", destination: "variant", removes: 1,
    });
  });
  const render = dataset => root.render(createElement(VariantReplacements, {
    address, dataset, save: payload => saves.push(payload),
  }));
  const button = label => [...document.querySelectorAll("button")].find(element => element.textContent.trim() === label);
  const click = async label => act(async () => button(label).click());

  try {
    await act(async () => render("A"));
    await click("Review removal");
    assert.deepEqual(posts[0], { kind: "remove", ...address, dataset: "A", position: a.position, alternate: a.alternate });
    assert.match(document.body.textContent, /Remove Bb5 and 1 saved variant line/);

    await act(async () => render("B"));
    assert.equal(reads, 2);
    assert.equal(Boolean(button("Review removal")), false);
    assert.equal(Boolean(button("Confirm removal")), false);
    assert.doesNotMatch(document.body.textContent, /Bb5/);
    await act(async () => release(Response.json({ dataset: "A", replacements: [a] })));
    assert.equal(Boolean(button("Review removal")), false);
    await click("Retry saved replacement moves");
    assert.match(document.body.textContent, /d4/);

    await click("Review removal");
    const authorized = { kind: "remove", ...address, dataset: "B", position: b.position, alternate: b.alternate };
    assert.deepEqual(posts[1], authorized);
    assert.equal(Boolean(button("Confirm removal")), false, "an echoed different move cannot authorize removal");
    assert.match(document.body.textContent, /Removal preview no longer matches this replacement/);
    assert.deepEqual(saves, []);
    await click("Review removal");
    assert.match(document.body.textContent, /Remove d4 and 1 saved variant line/);
    await click("Confirm removal");
    assert.deepEqual(saves.map(save => ({ command: save.command, address: save.draft.address })), [
      { command: "removal-3", address: authorized },
    ]);
    assert.equal(reads, 3);
    await studyChanged();
    assert.ok(!button("Confirm removal"));
    assert.ok(!button("Review removal"));
    assert.doesNotMatch(document.body.textContent, /d4/);
    assert.match(document.body.textContent, /hidden during your active Study/);
    await studyChanged();
    assert.match(document.body.textContent, /d4/);
    assert.ok(!button("Confirm removal"));
    assert.equal(saves.length, 1);
    assert.equal(reads, 5);

  } finally {
    await act(async () => root.unmount());
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.document;
    delete globalThis.window;
  }
});

test("mounted Coverage uses a base scan until a variant selection is confirmed for the active dataset", async t => {
  const { Gaps, Notifications } = await componentModule(`
    export { Gaps } from "./src/gaps.jsx";
    export { Notifications } from "./src/notifications.jsx";
  `);
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  let hidden = false;
  Object.defineProperty(document, "hidden", { get: () => hidden });
  const root = createRoot(document.querySelector("main"));
  const previous = Object.getOwnPropertyDescriptors(globalThis);
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const key = "tempo-lean-gap-draft-v1";
  const originalSelection = { book: "same-book/white", variant: "same-id", variantDataset: "A" };
  const values = new Map([[key, JSON.stringify(originalSelection)]]);
  Object.defineProperty(globalThis, "localStorage", { configurable: true, value: {
    getItem: name => values.get(name) ?? null, setItem: (name, value) => values.set(name, value),
    removeItem: name => values.delete(name),
  } });
  let dataset = "A";
  let reads = 0;
  let failActiveVariant = false;
  let release;
  const delayed = new Promise(resolve => { release = resolve; });
  const submitted = [];
  const reports = new Map();
  t.mock.method(globalThis, "fetch", async (path, request) => {
    switch (path) {
      case "/api/context": return Response.json({ dataset });
      case "/api/openings/repertoires/same-book/white?dataset=" + dataset:
        return Response.json({ id: "same-book", color: "white", example_line: "Italian", name_revision: 1 });
      case "/api/openings/repertoires?dataset=" + dataset: return Response.json([
        { id: "same-book", color: "white", example_line: "Italian", name_revision: 1 },
      ]);
      case "/api/coverage/variants/same-book/white?dataset=" + dataset: {
        if (failActiveVariant && dataset === "A") {
          return Response.json({ error: "List unavailable" }, { status: 503 });
        }
        if (dataset === "A") {
          return Response.json({ dataset: "A", variants: [{ id: "same-id", name: "Only A name" }] });
        }
        reads++;
        if (reads === 2) {
          return Response.json({ dataset: "A", variants: [{ id: "same-id", name: "Only A name" }] });
        }
        if (reads === 1) return delayed;
        return Response.json({ dataset: "B", variants: [{ id: "same-id", name: "Only B name" }] });
      }
      case "/api/coverage": {
        const scan = JSON.parse(request.body);
        submitted.push(scan);
        const id = "report-" + submitted.length;
        const { dataset: inboundDataset, ...reportScan } = scan;
        reports.set(id, { id, dataset, disclosure_basis: "fixture-basis", scan: reportScan, stale: Boolean(scan.variant),
          variant_name: scan.variant ? "Variant report for " + dataset : null,
          model: "Test", authored: 0, ended: 0, unresolved: 0, conflict: 0, total: 0, gaps: [] });
        return Response.json({ id });
      }
      default: {
        const [, id, category] = path.match(/^\/api\/coverage\/([^/]+)\/(gaps|studied)$/) ?? [];
        const report = reports.get(id);
        if (report) return report.dataset === dataset
          ? Response.json(category === "studied" ? { id, studied: 0 } : report)
          : Response.json({ error: "Report unavailable" }, { status: 404 });
        assert.fail("unexpected request " + path);
      }
    }
  });
  const button = title => [...document.querySelectorAll("button")].find(element => element.textContent.trim() === title);
  const click = async title => act(async () => {
    const element = button(title);
    assert.ok(element && !element.disabled && !element.closest("fieldset[disabled]"), title);
    element.click();
  });
  const visibility = async next => act(async () => {
    hidden = next;
    document.dispatchEvent(new window.Event("visibilitychange"));
  });

  try {
    await act(async () => root.render(createElement(Notifications, null, createElement(Gaps, { onDurableDenial: { current: null } }))));
    assert.match(document.body.textContent, /Only A name/);
    await click("Scan repertoire");
    assert.deepEqual([submitted[0].variant, submitted[0].dataset], ["same-id", "A"]);

    await visibility(true);
    failActiveVariant = true;
    await visibility(false);
    assert.match(document.body.textContent, /Waiting to confirm the saved variant/);
    assert.equal(button("Scan repertoire")?.disabled, true);
    assert.equal(submitted.length, 1, "unavailable variant choices cannot launch a base scan");
    failActiveVariant = false;
    await click("Reload variants");
    assert.match(document.body.textContent, /Only A name/);
    assert.equal(button("Scan repertoire")?.disabled, false);

    await visibility(true);
    dataset = "B";
    await visibility(false);
    assert.equal(reads, 1);
    assert.doesNotMatch(document.body.textContent, /Only A name|Edit variant|Variant report for A/);
    assert.match(document.body.textContent, /The saved variant is unavailable/);
    await click("Scan repertoire");
    assert.equal("variant" in submitted[1], false);
    assert.equal(submitted[1].dataset, "B");
    await act(async () => release(Response.json({ error: "List unavailable" }, { status: 503 })));
    assert.match(document.body.textContent, /List unavailable/);
    await click("Scan repertoire");
    assert.equal("variant" in submitted[2], false);
    assert.equal(submitted[2].dataset, "B");

    await click("Reload variants");
    assert.doesNotMatch(document.body.textContent, /Only A name/);
    assert.match(document.body.textContent, /no longer match this dataset/);
    await click("Reload variants");
    assert.match(document.body.textContent, /Only B name/);
    assert.equal(Boolean(button("Edit variant")), false, "same deterministic ID cannot select itself in dataset B");
    await click("Scan repertoire");
    assert.equal("variant" in submitted[3], false);
    assert.equal(submitted[3].dataset, "B");
    assert.deepEqual(JSON.parse(values.get(key)).variantDataset, originalSelection.variantDataset);

    await act(async () => {
      const option = document.querySelector('option[value="same-id"]');
      option.selected = true;
      option.closest("select").dispatchEvent(new window.Event("change", { bubbles: true }));
    });
    assert.ok(button("Edit variant"));
    await click("Scan repertoire");
    assert.deepEqual([submitted[4].variant, submitted[4].dataset], ["same-id", "B"]);
    await click("Retry scan");
    assert.deepEqual([submitted[5].variant, submitted[5].dataset], ["same-id", "B"],
      "retry attaches live dataset authority even when the stored scan omits it");
  } finally {
    await act(async () => root.unmount());
    for (const name of ["document", "window", "IS_REACT_ACT_ENVIRONMENT", "localStorage"]) {
      if (previous[name]) Object.defineProperty(globalThis, name, previous[name]);
      else delete globalThis[name];
    }
  }
});

test("a stalled variant delivery releases the journal lock and a late receipt cannot clear its successor", async t => {
  const { useVariantSave } = await componentModule();
  const { document, window } = parseHTML("<html><body><main></main><aside></aside><footer></footer></body></html>");
  const descriptors = Object.getOwnPropertyDescriptors(globalThis);
  const values = new Map();
  const lockTails = new Map();
  const heldLocks = new Set();
  Object.defineProperty(globalThis, "localStorage", { configurable: true, value: {
    getItem: key => values.get(key),
    setItem: (key, value) => values.set(key, value),
    removeItem: key => values.delete(key),
  } });
  Object.defineProperty(globalThis, "navigator", { configurable: true, value: {
    locks: { request(key, options, callback) {
      if (options.ifAvailable && heldLocks.has(key)) return Promise.resolve(callback(null));
      const result = (lockTails.get(key) ?? Promise.resolve()).then(async () => {
        heldLocks.add(key);
        try { return await callback({ name: key }); }
        finally { heldLocks.delete(key); }
      });
      lockTails.set(key, result.catch(() => {}));
      return result;
    } },
  } });
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const roots = ["main", "aside", "footer"].map(selector => createRoot(document.querySelector(selector)));
  const journals = [];
  function Journal({ index }) {
    journals[index] = useVariantSave(() => {});
    return null;
  }
  const makePayload = (dataset, command, pgn = "1. e4") => {
    const address = { kind: "gap", report: "report", gap: 0 };
    return { command, draft: { address, pgn }, expected: {
      command, dataset, address, draft: "digest-" + command, destination: "base",
    } };
  };
  const first = makePayload("A", "first");
  const successor = makePayload("A", "second");
  const otherDataset = makePayload("B", "third");
  const deliveries = [];
  let context = "A";
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (path === "/api/context") return Response.json({ dataset: context });
    const body = JSON.parse(request.body);
    return new Promise(resolve => deliveries.push({ body, resolve }));
  });
  const start = async (index, input, action = "save") => {
    let operation;
    await act(async () => { operation = journals[index][action](input); });
    return { operation };
  };
  const finish = async ({ operation }, delivery, response) => {
    await act(async () => { deliveries[delivery].resolve(response); await operation; });
  };
  try {
    await act(async () => roots[0].render(createElement(Journal, { index: 0 })));
    await act(async () => roots[1].render(createElement(Journal, { index: 1 })));
    context = "B";
    await act(async () => roots[2].render(createElement(Journal, { index: 2 })));
    heldLocks.add("tempo-lean-variant-save-v1:A");
    await act(async () => { await journals[0].save(first); });
    assert.equal(deliveries.length, 0, "a pre-held journal lock rejects promptly without starting delivery");
    assert.match(journals[0].notice, /Another tab/);
    heldLocks.delete("tempo-lean-variant-save-v1:A");
    const stalled = await start(0, first);
    assert.equal(deliveries.length, 1);
    await act(async () => { await journals[1].save(successor); });
    assert.equal(deliveries.length, 1, "a different command cannot take an unresolved journal");
    await act(async () => { await journals[1].save(makePayload("A", "first", "1. d4")); });
    assert.equal(deliveries.length, 1, "a colliding ID cannot change the saved bytes");

    const isolated = await start(2, otherDataset);
    assert.equal(deliveries[1].body.dataset, "B");
    await finish(isolated, 1, Response.json(otherDataset.expected));
    assert.equal(journals[2].pending, null);
    assert.deepEqual(journals[0].pending, first);

    const retry = await start(1, journals[1].pending);
    assert.deepEqual(deliveries[2].body, deliveries[0].body);
    await finish(retry, 2, Response.json(first.expected));
    assert.equal(journals[1].pending, null);
    const later = await start(1, successor);
    assert.deepEqual(journals[0].pending, successor);
    await finish(stalled, 0, Response.json(first.expected));
    assert.deepEqual(journals[0].pending, successor);
    assert.deepEqual(journals[1].pending, successor);
    await finish(later, 3, Response.json(successor.expected));
    assert.equal(journals[0].pending, null);
    assert.equal(journals[1].pending, null);

    const stale = makePayload("A", "stale");
    const attempted = await start(0, stale);
    await finish(attempted, 4, Response.json({ code: "stale_gap", error: "Old basis" }, { status: 409 }));
    assert.deepEqual(journals[1].pending, stale, "a stale delivery alone cannot settle the journal");
    const peer = await start(0, stale);
    const abandon = await start(1, stale, "discard");
    assert.deepEqual(deliveries[6].body, { discard: deliveries[5].body });
    const { destination: _destination, ...addressed } = stale.expected;
    await finish(abandon, 6, Response.json({ ...addressed, draft: "another-draft", discarded: true }));
    assert.deepEqual(journals[1].pending, stale, "an unbound terminal response cannot clear the journal");
    const confirmed = await start(1, stale, "discard");
    await finish(confirmed, 7, Response.json({ ...addressed, discarded: true }));
    assert.equal(journals[0].pending, null);
    assert.equal(journals[1].pending, null);
    assert.match(journals[1].notice, /Pending variant save discarded/);
    const next = makePayload("A", "after-discard");
    const current = await start(1, next);
    await finish(peer, 5, Response.json({ ...addressed, discarded: true }));
    assert.deepEqual(journals[0].pending, next, "late terminal reply cleared a successor");
    await finish(current, 8, Response.json(next.expected));
    assert.equal(journals[1].pending, null);
  } finally {
    await act(async () => roots.forEach(root => root.unmount()));
    for (const key of ["localStorage", "navigator", "document", "window", "IS_REACT_ACT_ENVIRONMENT"]) {
      if (descriptors[key]) Object.defineProperty(globalThis, key, descriptors[key]);
      else delete globalThis[key];
    }
  }
});

test("draft fingerprint computes known SHA-256 across large drafts", async () => {
  const { draftDigest } = await componentModule('export { draftDigest } from "./src/gap_journal.js";');
  assert.equal(draftDigest("abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
  assert.match(draftDigest("a".repeat(256 * 1024 + 1)), /^[a-f0-9]{64}$/);
  assert.match(draftDigest("é".repeat(128 * 1024 + 1)), /^[a-f0-9]{64}$/);
});
