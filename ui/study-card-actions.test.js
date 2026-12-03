import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { build } from "esbuild";

test("card delivery retains a known Bury receipt and clears an oversized draft", async t => {
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: fileURLToPath(new URL(".", import.meta.url)),
    entryPoints: ["src/study_card_actions.js"],
    bundle: true,
    format: "cjs",
    platform: "node",
    write: false,
    plugins: [{
      name: "card-journal-fixture",
      setup(builder) {
        builder.onResolve({ filter: /answer-journal\.js$/ }, () => ({ path: "journal", namespace: "fixture" }));
        builder.onLoad({ filter: /^journal$/, namespace: "fixture" }, () => ({
          contents: `
            export const cardActionScope = () => "study";
            export const pendingCardAction = async () => null;
            export const saveCardAction = command => globalThis.testCardJournal.save(command);
            export const acknowledgeCardAction = command => globalThis.testCardJournal.clear(command);
          `,
        }));
      },
    }],
  });
  let pending;
  let fails = true;
  globalThis.testCardJournal = {
    async save(command) {
      assert.ok(!pending || pending.request === command.request);
      pending = command;
    },
    async clear(command) {
      if (fails) throw new Error("IndexedDB cleanup failed");
      if (pending?.request === command.request) pending = undefined;
    },
  };
  const requests = [];
  t.mock.method(globalThis, "fetch", async (path, options) => {
    requests.push(JSON.parse(options.body));
    if (path === "/api/tactics/replace") return Response.json({ error: "Payload too large" }, { status: 413 });
    assert.equal(path, "/api/study/card-action");
    return Response.json({ kind: "buried", until: "2026-12-04" });
  });
  const module = { exports: {} };
  try {
    new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
    const { deliverCardAction } = module.exports;
    const command = { dataset: "fixture", request: "one", action: { kind: "bury" } };
    assert.deepEqual(await deliverCardAction(command), { kind: "buried", until: "2026-12-04" });
    assert.equal(pending, command);
    assert.equal((await deliverCardAction(command)).kind, "buried");
    assert.deepEqual(requests, [command]);
    fails = false;
    await deliverCardAction(command);
    await Promise.resolve();
    assert.equal(pending, undefined);
    assert.deepEqual(requests, [command]);
    const oversized = { dataset: "fixture", request: "oversized", action: {
      kind: "replace_tactic", target: { card: "puzzle", version: "saved" }, name: "Puzzle", pgn: "Large PGN",
    } };
    await assert.rejects(deliverCardAction(oversized), { status: 413 });
    assert.equal(pending, undefined, "the editor can journal a corrected command after an oversized draft is rejected");
  } finally {
    delete globalThis.testCardJournal;
  }
});

test("mounted Study continues grading after a failed Mark", async t => {
  const { parseHTML } = await import("linkedom");
  const { act, createElement } = await import("react");
  const { createRoot } = await import("react-dom/client");
  const uiDir = fileURLToPath(new URL(".", import.meta.url));
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  const fakeGlobals = {
    window, document,
    HTMLElement: window.HTMLElement,
    IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: callback => setTimeout(callback, 0),
    cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ getPropertyValue: () => "" }),
    ResizeObserver: class { observe() {} disconnect() {} },
  };
  const previous = Object.fromEntries(Object.keys(fakeGlobals).map(key => [key, globalThis[key]]));
  Object.assign(globalThis, fakeGlobals);
  const { outputFiles: [bundle] } = await build({
    stdin: { contents: `export { Study } from "./src/study.jsx"; export { Notifications } from "./src/notifications.jsx";`,
      resolveDir: uiDir },
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"],
    loader: { ".svg": "dataurl" }, write: false,
    plugins: [{
      name: "Study journal adapters",
      setup(plugin) {
        plugin.onResolve({ filter: /^\.\/(answer-journal|puzzle-journal)\.js$/ },
          args => ({ path: args.path, namespace: "fixture" }));
        plugin.onLoad({ filter: /journal\.js$/, namespace: "fixture" }, args => ({
          resolveDir: uiDir,
          contents: args.path.includes("answer")
            ? `export * from "./src/answer-journal.js";
               export const pendingCardAction = async () => null;
               export const saveCardAction = async () => {};
               export const acknowledgeCardAction = async () => {};
               export const nextSavedAnswer = async () => null;
               export const nextOpeningAction = async () => null;
               export const savedOpeningLeave = async () => null;
               export const importPredecessorAnswer = async () => {};
               export const saveAnswer = async intent => intent;
               export const resolveAnswer = async () => {};`
            : `export * from "./src/puzzle-journal.js";
               export const nextPuzzleCommand = async () => null;`,
        }));
      },
    }],
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const { Study, Notifications } = module.exports;
  const commands = [];
  const dataset = "test-dataset";
  const day = "2026-12-03";
  const card = {
    dataset, attempt: 21, kind: "tactic", title: "", color: "white",
    fen: "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1",
    legal: ["e2e4"], activity_mode: "single_answer", result: null, editable: true, study_day: day,
  };
  t.mock.method(globalThis, "fetch", async (path, options) => {
    const url = new URL(path, "http://tempo.test");
    switch (url.pathname) {
      case "/api/study": return Response.json(card);
      case "/api/study/counts": return Response.json({ dataset, day, reviews: 1, new: 0, preparing: false, opening_order: "standard" });
      case "/api/study/card-action":
        commands.push(JSON.parse(options.body));
        return Response.json({ error: "Writer temporarily busy" }, { status: 503 });
      case "/api/study/answer":
        commands.push(JSON.parse(options.body));
        return Response.json({ rating: "Again", display_move: "e2e4", answers: ["e2e4"] });
      case "/api/study/card-notes":
        return Response.json({ error: "Optional notes unavailable" }, { status: 503 });
      case "/api/study/notes/21/address":
        return Response.json({ code: "note_missing" }, { status: 404 });
      default: assert.fail("Unexpected Study request " + path);
    }
  });
  const root = createRoot(document.querySelector("main"));
  const button = name => [...document.querySelectorAll("button")].find(element => element.textContent === name);
  const click = name => button(name).dispatchEvent(new window.Event("click", { bubbles: true }));
  try {
    const sounds = { play() {}, cancel() {} };
    await act(async () => { root.render(createElement(Notifications, null, createElement(Study, { sounds }))); });
    assert.ok(button("Edit"), "editor availability comes from the issued card");
    await act(async () => { click("Mark"); });
    assert.equal(commands[0].action.kind, "mark");
    assert.equal(button("Reveal answer").disabled, false);
    assert.ok(button("Retry Mark"));
    await act(async () => { click("Reveal answer"); });
    assert.equal(commands[1].attempt, 21);
    assert.match(document.querySelector("main").textContent, /Again/);
    assert.ok(button("Edit"), "optional notes failure leaves Edit available");
  } finally {
    await act(async () => { root.unmount(); });
    for (const [key, value] of Object.entries(previous)) {
      if (value === undefined) delete globalThis[key]; else globalThis[key] = value;
    }
  }
});

test("Marked cards resumes a recovered tactic replacement through its editor without displaying the draft", async t => {
  const { parseHTML } = await import("linkedom");
  const { act, createElement, useState } = await import("react");
  const { createRoot } = await import("react-dom/client");
  const uiDir = fileURLToPath(new URL(".", import.meta.url));
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  const cleared = [];
  const fakeGlobals = { window, document, IS_REACT_ACT_ENVIRONMENT: true,
    clearTestDraft: command => cleared.push(command.request) };
  const previous = Object.fromEntries(Object.keys(fakeGlobals).map(key => [key, globalThis[key]]));
  Object.assign(globalThis, fakeGlobals);
  const target = { dataset: "test-dataset", card: "old-puzzle", version: "original" };
  const draft = "1. e4 e5 2. Nf3";
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: uiDir,
    stdin: { contents: `export { MarkedCards } from "./src/marked_cards.jsx";
      export { PersonalTacticEditor } from "./src/card_editors.jsx";`, resolveDir: uiDir }, bundle: true,
    platform: "node", format: "cjs", external: ["react", "react-dom"], loader: { ".svg": "dataurl" },
    write: false,
    plugins: [{
      name: "Saved tactic draft fixture",
      setup(plugin) {
        plugin.onResolve({ filter: /^\.\/answer-journal\.js$/ },
          () => ({ path: "journal", namespace: "fixture" }));
        plugin.onLoad({ filter: /^journal$/, namespace: "fixture" }, () => ({
          resolveDir: uiDir,
          contents: `export * from "./src/answer-journal.js";
            export const saveCardAction = async () => {};
            export const acknowledgeCardAction = async command => globalThis.clearTestDraft(command);
            export const pendingCardAction = async (_, scope) => scope === "manage" ? ({
              dataset: ${JSON.stringify(target.dataset)}, request: "recovered-request",
              action: { kind: "replace_tactic", target: ${JSON.stringify({ card: target.card, version: target.version })}, name: "Saved draft", pgn: ${JSON.stringify(draft)} },
            }) : null;`,
        }));
      },
    }],
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const requests = [];
  const replacementPosts = [];
  t.mock.method(globalThis, "fetch", async (path, options) => {
    const url = new URL(path, "http://tempo.test");
    if (url.pathname === "/api/study/marked") return Response.json([]);
    requests.push(url.pathname);
    const body = JSON.parse(options.body);
    if (url.pathname === "/api/study/card-action") {
      assert.equal(body.action.kind, "open_authoring");
      assert.equal(body.action.authorization, "authoring-token");
      return Response.json({ kind: "editor" });
    }
    assert.equal(url.pathname, "/api/tactics/replace");
    replacementPosts.push(body);
    if (replacementPosts.length === 1) {
      return Response.json({ code: "capture_setup_mismatch", error: "The solver would play e4 e5." }, { status: 503 });
    }
    if (replacementPosts.length === 2) {
      return Response.json({ code: "card_answer_hidden", error: "End the active exercise to continue.",
        activity: { kind: "tactic", attempt: 2 }, authorization: "authoring-token" }, { status: 409 });
    }
    return Response.json({ kind: "replaced" });
  });
  const root = createRoot(document.querySelector("main"));
  const button = name => [...document.querySelectorAll("button")].find(element => element.textContent === name);
  const click = name => act(async () => { button(name).dispatchEvent(new window.Event("click", { bubbles: true })); });
  let saved = 0;
  function Recovery() {
    const [editing, setEditing] = useState(null);
    return editing
      ? createElement(module.exports.PersonalTacticEditor, { target: editing, onSaved: () => saved++ })
      : createElement(module.exports.MarkedCards, { dataset: target.dataset, onEdit: detail => {
        assert.deepEqual(Object.keys(detail).sort(), ["kind", "target"]);
        assert.equal(detail.kind, "tactic");
        assert.deepEqual(detail.target, { card: target.card, version: target.version });
        setEditing({ ...detail.target, dataset: target.dataset });
      } });
  }
  try {
    await act(async () => { root.render(createElement(Recovery)); });
    await click(button("Resume puzzle edit") ? "Resume puzzle edit" : "Retry saved card change");
    assert.deepEqual(requests, [], "opening the recovered editor neither posts a draft nor reads the solution");
    assert.equal(document.querySelector("textarea"), null);
    assert.doesNotMatch(document.querySelector("main").textContent, /e4 e5/);
    assert.ok(button("Retry saved change"));
    assert.ok(!button("End exercise and open editor"));
    await click("Retry saved change");
    assert.deepEqual(requests, ["/api/tactics/replace"]);
    assert.doesNotMatch(document.querySelector("main").textContent, /e4 e5/);
    await click("Retry saved change");
    assert.deepEqual(cleared, [], "the unaccepted draft remains in the journal during disclosure");
    await click("End exercise and open editor");
    await click("Retry saved change");
    assert.deepEqual(requests, ["/api/tactics/replace", "/api/tactics/replace", "/api/study/card-action", "/api/tactics/replace"]);
    assert.equal(replacementPosts[0].pgn, draft);
    assert.deepEqual(replacementPosts, Array(3).fill(replacementPosts[0]));
    assert.equal(cleared.filter(request => request === "recovered-request").length, 1);
    assert.equal(saved, 1);
    assert.equal(document.querySelector("textarea"), null);
    assert.doesNotMatch(document.querySelector("main").textContent, /e4 e5/);
  } finally {
    await act(async () => { root.unmount(); });
    for (const [key, value] of Object.entries(previous)) {
      if (value === undefined) delete globalThis[key]; else globalThis[key] = value;
    }
  }
});

test("marked notes reload the saved revision and can be edited again after a conflict", async t => {
  const { parseHTML } = await import("linkedom");
  const { act, createElement } = await import("react");
  const { createRoot } = await import("react-dom/client");
  const uiDir = fileURLToPath(new URL(".", import.meta.url));
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  const fakeGlobals = {
    window, document,
    HTMLElement: window.HTMLElement,
    IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: callback => setTimeout(callback, 0),
    cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ getPropertyValue: () => "" }),
    ResizeObserver: class { observe() {} disconnect() {} },
  };
  const previous = Object.fromEntries(Object.keys(fakeGlobals).map(key => [key, globalThis[key]]));
  Object.assign(globalThis, fakeGlobals);
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: uiDir, entryPoints: ["src/marked_cards.jsx"], bundle: true,
    platform: "node", format: "cjs", external: ["react", "react-dom"], loader: { ".svg": "dataurl" },
    write: false,
    plugins: [{
      name: "Marked notes journal fixture",
      setup(plugin) {
        plugin.onResolve({ filter: /^\.\/answer-journal\.js$/ },
          () => ({ path: "journal", namespace: "fixture" }));
        plugin.onLoad({ filter: /^journal$/, namespace: "fixture" }, () => ({
          resolveDir: uiDir,
          contents: `export * from "./src/answer-journal.js";
            export const saveCardAction = async () => {};
            export const acknowledgeCardAction = async () => {};
            export const pendingCardAction = async () => null;`,
        }));
      },
    }],
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const target = { card: "marked-card", version: "card-version" };
  const route = { fen: "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1", moves: ["e2e4"] };
  const mark = { id: 1, title: "Marked puzzle", current: true };
  const original = { explanation: "Original explanation", annotation: "", shapes: [] };
  const remote = { ...original, explanation: "Other tab saved an explanation" };
  let persisted = { revision: 0, notes: original };
  const submissions = [];
  t.mock.method(globalThis, "fetch", async (path, options) => {
    const url = new URL(path, "http://tempo.test");
    if (url.pathname === "/api/study/marked") return Response.json([mark]);
    if (url.pathname === "/api/study/marked/card") {
      return Response.json({ target, route, title: mark.title, kind: "tactic", saved_notes: persisted });
    }
    assert.equal(url.pathname, "/api/study/card-action");
    const { action } = JSON.parse(options.body);
    assert.equal(action.kind, "annotate");
    assert.deepEqual(action.target, target);
    submissions.push(action);
    if (action.revision !== persisted.revision) return Response.json({ code: "stale_card_version",
      error: "The card changed. Reopen it before making changes." }, { status: 409 });
    persisted = { revision: persisted.revision + 1, notes: action.notes };
    return Response.json({ kind: "annotated", revision: persisted.revision });
  });
  const root = createRoot(document.querySelector("main"));
  const button = name => [...document.querySelectorAll("button")].find(element => element.textContent === name);
  const click = name => act(async () => { button(name).dispatchEvent(new window.Event("click", { bubbles: true })); });
  try {
    await act(async () => { root.render(createElement(module.exports.MarkedCards, { dataset: "test-dataset" })); });
    await click("Marked puzzle");
    assert.equal(document.querySelector("textarea").defaultValue, original.explanation);
    await click("Add marking");
    persisted = { revision: 1, notes: remote };
    await click("Save notes");
    assert.equal(submissions[0].revision, 0);
    assert.ok(button("Remove e2 highlight"), "a conflict keeps the local draft until explicit reload");
    await click(button("Reload saved notes") ? "Reload saved notes" : "Reload");
    const cleared = !button("Remove e2 highlight");
    await click("Add marking");
    await click("Save notes");
    assert.equal(submissions[1].revision, 1, "reload uses the revision just read from the server");
    assert.ok(cleared, "reload shows the other tab's saved notes before reapplying changes");
    assert.deepEqual(persisted, { revision: 2, notes: { ...remote, shapes: [{ ply: 0, orig: "e2", dest: null }] } });
    assert.equal(document.querySelector("textarea").defaultValue, remote.explanation);
    assert.match(document.querySelector("main").textContent, /Notes saved/);
    await click("Remove e2 highlight");
    await click("Save notes");
    assert.equal(submissions[2].revision, 2, "an accepted save supplies the next revision without reloading");
    assert.deepEqual(persisted, { revision: 3, notes: remote });
  } finally {
    await act(async () => { root.unmount(); });
    for (const [key, value] of Object.entries(previous)) {
      if (value === undefined) delete globalThis[key]; else globalThis[key] = value;
    }
  }
});
