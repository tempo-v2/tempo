import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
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

test("mounted App fences draft recovery and resumes post-settlement edits across navigation and reload", { timeout: 6000 }, async t => {
  const dir = fileURLToPath(new URL("./src", import.meta.url));
  const source = await readFile(new URL("./src/main.jsx", import.meta.url), "utf8");
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: dir,
    stdin: { contents: source.slice(0, source.indexOf('\nconst root = document.getElementById("root")')) +
      "\nexport { App, Notifications };", resolveDir: dir, loader: "jsx" },
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"], loader: { ".css": "empty" }, write: false,
  });
  const { window, document } = parseHTML("<html><body><div id='root'></div></body></html>");
  window.matchMedia = () => ({ matches: true });
  const legacyKey = "tempo-opening-browser-draft";
  const parkedA = legacyKey + ":dataset:A";
  const journalKey = "tempo-opening-continuation:A";
  const aDraft = { dataset: "A", source: "browser", continuationId: "a-draft", start_at: 0,
    moves: ["e2e4"], destination: "new", color: "white", name: "A draft" };
  const pending = { ...aDraft, saveRequest: { dataset: "A", request: "a-save", name: aDraft.name,
    route: { moves: aDraft.moves }, color: "white", destination: { kind: "new" }, start_at: 0 } };
  const session = new Map([[legacyKey, JSON.stringify(aDraft)]]);
  const local = new Map([[journalKey, JSON.stringify(pending)], ["tempo-v2-board-sounds", "false"]]);
  const storage = values => ({
    getItem: key => values.get(key) ?? null,
    setItem: (key, value) => values.set(key, value),
    removeItem: key => values.delete(key),
  });
  const globals = {
    window, document, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
    Event: window.Event, navigator: { locks: { request: async (_, callback) => callback() } },
    requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ getPropertyValue: () => "" }),
    ResizeObserver: class { observe() {} disconnect() {} },
    sessionStorage: storage(session), localStorage: storage(local),
  };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
  for (const [key, value] of Object.entries(globals)) {
    Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
  }
  let dataset = "B";
  let holdContext = true;
  let confirmContext;
  const deliveries = [];
  const similar = [];
  const unexpected = [];
  t.mock.method(globalThis, "fetch", async (path, request) => {
    switch (path) {
      case "/api/context": return holdContext
        ? new Promise(resolve => { confirmContext = () => resolve(Response.json({ dataset })); })
        : Response.json({ dataset });
      case "/api/openings/browse": return Response.json({ kind: "page", books: [] });
      case "/api/openings/repertoires": return Response.json([
        { id: "saved", color: "white", example_line: "Saved repertoire", name_revision: 1 },
      ]);
      case "/api/openings/engine-moves": return Response.json({ status: "unavailable" });
      case "/api/openings/maia": return Response.json({ kind: "unavailable" });
      case "/api/openings/similar-moves":
        similar.push(JSON.parse(request.body));
        return Response.json({ status: "dataset_changed" });
      case "/api/openings":
        deliveries.push(JSON.parse(request.body));
        if (deliveries.at(-1).request === "a-save") {
          return Response.json({ error: "Edit this line and try again." }, { status: 422 });
        }
        return Response.json({});
      default: unexpected.push(path); return Response.json({}, { status: 404 });
    }
  });
  const button = label => [...document.querySelectorAll("button")].find(button => button.textContent === label);
  const click = label => act(async () => {
    const target = button(label);
    assert.ok(target && !target.disabled, label);
    target.click();
  });
  const submit = label => act(async () => {
    const target = button(label);
    assert.ok(target && !target.disabled, label);
    target.closest("form").dispatchEvent(new window.Event("submit", { bubbles: true, cancelable: true }));
  });
  async function playA3() {
    const board = document.querySelector('[aria-label="Interactive chessboard"]');
    for (const key of ["ArrowUp", "Enter", "ArrowUp", "Enter"]) {
      await act(async () => {
        const event = new window.Event("keydown", { bubbles: true, cancelable: true });
        Object.defineProperty(event, "key", { value: key });
        board.dispatchEvent(event);
      });
    }
    await act(() => new Promise(resolve => setTimeout(resolve, 5)));
  }
  const module = { exports: {} };
  let root;
  try {
    new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
    const { App, Notifications } = module.exports;
    async function mount() {
      root = createRoot(document.querySelector("#root"));
      await act(async () => root.render(createElement(Notifications, null, createElement(App))));
    }
    await mount();
    const headingBeforeContext = document.querySelector("h1")?.textContent;
    // The Browse tab still has to fence the draft even if a stale startup view appeared.
    if (headingBeforeContext !== "Browse openings") await click("Browse");
    assert.equal(Boolean(button("Resume line draft")), false, "unverified profile cannot offer the old draft");
    assert.equal(headingBeforeContext, "Browse openings", "startup never opens the old Library draft before verification");
    holdContext = false;
    await act(async () => confirmContext());
    assert.equal(Boolean(button("Resume line draft")), false, "B cannot resume A's draft");
    await playA3();
    await click("Analyze position");
    await click("Add to repertoire");
    assert.equal(document.querySelector("h1").textContent, "Save analysis line");
    assert.doesNotMatch(document.body.textContent, /belongs to another Tempo profile/);
    assert.equal(session.get(legacyKey), JSON.stringify(aDraft), "B parking leaves the old A draft intact");
    assert.equal(local.get(journalKey), JSON.stringify(pending));

    const bForm = button("Save opening").closest("form");
    const selectDestination = value => act(async () => {
      const select = bForm.querySelector("select");
      select.querySelector(`option[value="${value}"]`).selected = true;
      select.dispatchEvent(new window.Event("change", { bubbles: true }));
    });
    await selectDestination("saved/white");
    await click("Find similar moves");
    assert.deepEqual(similar, [{ dataset: "B", fen: "rnbqkbnr/pppppppp/8/8/8/P7/1PPPPPPP/RNBQKBNR b KQkq - 0 1",
      repertoire_id: "saved", color: "white" }]);
    assert.match(document.body.textContent, /profile changed/);
    await selectDestination("new");
    await submit("Save opening");
    assert.equal(document.querySelector("h1").textContent, "Browse openings");
    assert.equal(deliveries.length, 1);
    assert.equal(deliveries[0].dataset, "B");
    assert.deepEqual(deliveries[0].route.moves, ["a2a3"]);
    assert.equal(session.get(legacyKey), JSON.stringify(aDraft));
    assert.equal(local.get(journalKey), JSON.stringify(pending));

    await act(async () => root.unmount());
    dataset = "A";
    await mount();
    assert.equal(document.querySelector("h1").textContent, "Browse openings");
    await click("Resume line draft");
    assert.equal(document.querySelector("h1").textContent, "Save analysis line");
    assert.ok(button("Retry save") && !button("Retry save").disabled, "only A can retry the exact original save");
    assert.equal(session.get(legacyKey), JSON.stringify(aDraft));
    assert.equal(local.get(journalKey), JSON.stringify(pending));

    await submit("Retry save");
    assert.deepEqual(deliveries.at(-1), pending.saveRequest);
    assert.match(document.body.textContent, /Edit this line and try again\./);
    assert.equal(JSON.parse(local.get(journalKey)).saveRequest, null);
    await click("Undo");
    await playA3();
    assert.deepEqual(JSON.parse(session.get(parkedA)).moves, ["a2a3"]);
    assert.deepEqual(JSON.parse(local.get(journalKey)).moves, ["e2e4"]);
    await click("Browse");
    await click("Resume line draft");
    assert.deepEqual(JSON.parse(session.get(parkedA)).moves, ["a2a3"], "Browse resumes the edited line after definite rejection");

    await act(async () => root.unmount());
    await mount();
    await click("Resume line draft");
    await submit("Save opening");
    assert.equal(deliveries.at(-1).dataset, "A");
    assert.notEqual(deliveries.at(-1).request, pending.saveRequest.request);
    assert.deepEqual(deliveries.at(-1).route.moves, ["a2a3"], "reload keeps the edited line for the next delivery");

    // The receipt may settle the journal before a tab writes new session state.
    const replaced = { ...aDraft, replacementSaved: true, replacementEntry: null };
    const replacementEntry = { command: { dataset: "A", request: "accepted-replacement" } };
    const edited = { ...aDraft, name: "Edited suffix", moves: ["e2e4", "e7e5"], replacementSaved: false, replacementEntry };
    local.set(journalKey, JSON.stringify(replaced));
    session.set(legacyKey + ":last", "A");
    session.set(parkedA, JSON.stringify({ ...edited, continuationId: "another-continuation" }));
    await act(async () => root.unmount());
    await mount();
    await click("Resume line draft");
    assert.deepEqual(JSON.parse(session.get(parkedA)).moves, aDraft.moves, "a different continuation cannot supply edits");

    session.set(parkedA, JSON.stringify(edited));
    await act(async () => root.unmount());
    await mount();
    await click("Resume line draft");
    assert.match(document.body.textContent, /Reply replaced\. Your continuation is ready to save\./);
    assert.equal(Boolean(button("Resume reply replacement")), false);
    await submit("Save continuation");
    assert.equal(deliveries.at(-1).name, "Edited suffix");
    assert.deepEqual(deliveries.at(-1).route.moves, ["e2e4", "e7e5"]);
    assert.deepEqual(unexpected, []);
  } finally {
    if (root) await act(async () => root.unmount());
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else delete globalThis[key];
    }
  }
});
