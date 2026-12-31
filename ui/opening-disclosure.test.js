import { installBoardGeometry, playBoardMove } from "./board-fixture.js";
import { Chess } from "chess.js";
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { commandAttempt, selectionAttempt } from "./src/api.js";

async function mountFixture() {
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: fileURLToPath(new URL(".", import.meta.url)),
    stdin: {
      contents: 'export * from "./src/opening_patterns.jsx"; export * from "./src/game_feedback.jsx"; export { PuzzleBoard } from "./src/puzzle_play.jsx"; export { OpeningBrowser } from "./src/opening_browser.jsx"; export { Tactics } from "./src/library.jsx";',
      resolveDir: fileURLToPath(new URL(".", import.meta.url)),
    },
    bundle: true,
    platform: "node",
    format: "cjs",
    external: ["react", "react-dom"],
    loader: { ".svg": "dataurl" },
    write: false,
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);

  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  const cleanup = async () => {
    await act(async () => { root.unmount(); });
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.window;
    delete globalThis.document;
  };
  return { ...module.exports, document, window, root, cleanup };
}

async function fixture(t, { unavailableWorker = false } = {}) {
  const { GameFeedback, OpeningPatterns, document, window, root, cleanup } = await mountFixture();
  const listeners = new Set();
  const original = globalThis.BroadcastChannel;
  globalThis.BroadcastChannel = class {
    constructor(name) { this.name = name; listeners.add(this); }
    postMessage(data) {
      for (const peer of listeners) if (peer !== this && peer.name === this.name) peer.onmessage?.({ data });
    }
    close() { listeners.delete(this); }
  };
  t.after(async () => {
    await cleanup();
    globalThis.BroadcastChannel = original;
    assert.equal(listeners.size, 0);
  });
  const game = { id: "g", learner_color: "white", dataset: "d", route: { moves: ["d2d4"] } };
  const book = { id: "b", color: "white", example_line: "White" };
  const address = { game: game.id, repertoire: book.id, learner_color: game.learner_color };
  const basis = "a".repeat(64);
  const version = { repertoire_revision: 1, comparator_version: 1 };
  const ready = { state: "ready", evaluated: 1 };
  const data = {
    review: { ...address, basis, outcome: "departure", color: "white", ply: 0, move_number: 1, played: "d4", prepared: ["e4"] },
    comparison: { ...address, revision: 1, state: "complete", current: true, completed: { ...version, generation: 1 },
      report: { ...address, ...version, followed: 0, differed: 1, unassessed: 0, decisions: [
        { ply: 0, move_number: 1, played: { uci: "d2d4", san: "d4" }, outcome: "differed", expected: { san: "e4" } }] } },
    patterns: { dataset: "d", basis, games: ready, study: ready, rows: [{ id: "one", kind: "miss", expected: "e4" }] },
    detail: { dataset: "d", games_state: "ready", study_state: "ready", moves: [], examples: [
      { source: "games", reference: "g", ply: 0, label: "Opponent", played: "d4" }] },
  };
  const reads = [];
  const state = { reads };
  t.mock.timers.enable({ apis: ["setTimeout"] });
  t.mock.method(globalThis, "fetch", async (path, options) => {
    const { pathname, searchParams } = new URL(path, "http://tempo.test");
    if (options.method === "POST" && pathname === "/api/openings/patterns" && unavailableWorker) {
      state.attempts = (state.attempts || 0) + 1;
      return Response.json({ code: "view_unavailable" }, { status: 503 });
    }
    if (options.method === "POST") return Response.json({});
    if (pathname === "/api/context") return Response.json({ dataset: "d" });
    if (pathname === "/api/openings/repertoires") return Response.json([book]);
    if (pathname.endsWith("/g/repertoires")) return Response.json({ ...address, choices: [book], more: false });
    const target = pathname.includes("/feedback/") ? "comparison" : pathname.includes("/opening-review/") ? "review"
      : searchParams.has("pattern") ? "detail" : "patterns";
    reads.push({ target, searchParams, signal: options.signal });
    if (state.holdBody && target === "comparison") return {
      ok: true, json: () => new Promise(resolve => { state.finish = () => resolve(data.comparison); }),
    };
    if (state.hold && target === "review") return new Promise(resolve => { state.finish = () => resolve(Response.json(data.review)); });
    if (state.denied?.includes(target)) return Response.json({ code: "opening_answer_withheld" }, { status: 409 });
    if (state.failed) return Response.json({ code: "view_unavailable" }, { status: 503 });
    if (searchParams.has("known_basis")) return Response.json({ ...address, basis, outcome: "unchanged" });
    if (searchParams.has("known_result")) return Response.json({ ...data.comparison, report: null });
    return Response.json(data[target]);
  });
  state.render = key => act(async () => root.render(createElement("div", null,
    createElement(GameFeedback, { key, game, ply: 0, onSelect() {} }), createElement(OpeningPatterns))));
  await state.render(0);
  await act(async () => {
    const comparison = document.querySelector(".game-comparison");
    comparison.open = true;
    comparison.dispatchEvent(new window.Event("toggle", { bubbles: true }));
    document.querySelector(".opening-patterns tbody button").click();
  });
  state.visible = () => [".opening-game-review", ".feedback-position", ".opening-patterns", ".pattern-examples"]
    .map((selector, index) => document.querySelector(selector)?.textContent.includes(index === 3 ? "Opponent" : "e4") ?? false);
  state.tick = ms => act(async () => { t.mock.timers.tick(ms); });
  assert.deepEqual(state.visible(), [true, true, true, true]);
  return state;
}

test("mounted reports revoke cached answers on denial, recover uncached and clear transient failures", async t => {
  const state = await fixture(t);
  state.denied = ["comparison", "review", "patterns", "detail"];
  await state.tick(5000);
  assert.ok(state.reads.some(r => r.searchParams.has("known_result")));
  assert.ok(state.reads.some(r => r.searchParams.has("known_basis")));
  assert.deepEqual(state.visible(), [false, false, false, false]);
  state.denied = [];
  const before = state.reads.length;
  await state.tick(5000);
  assert.deepEqual(state.visible(), [true, true, true, true]);
  assert.ok(state.reads.slice(before).every(r => !r.searchParams.has("known_result") && !r.searchParams.has("known_basis")));
  state.failed = true;
  await state.tick(5000);
  assert.deepEqual(state.visible(), [false, false, false, false]);
});

test("expanded detail independently rechecks access while unrelated views stay available", async t => {
  const state = await fixture(t);
  state.denied = ["detail"];
  await state.tick(2500);
  assert.deepEqual(state.visible(), [true, true, true, false]);
});

test("hiding removes all answers and return reauthorizes each report", async t => {
  const state = await fixture(t);
  const hide = hidden => act(async () => {
    Object.defineProperty(document, "hidden", { value: hidden, configurable: true });
    document.dispatchEvent(new window.Event("visibilitychange"));
  });
  await hide(true);
  assert.deepEqual(state.visible(), [false, false, false, false]);
  const count = state.reads.length;
  await state.tick(5000);
  assert.equal(state.reads.length, count);
  state.denied = ["review"];
  await hide(false);
  assert.deepEqual(state.visible(), [false, true, true, true]);
});

test("a second tab issues and settles a prompt while a pre-issue review is in flight", async t => {
  const state = await fixture(t);
  state.hold = true;
  await state.tick(5000);
  const pending = state.reads.findLast(r => r.target === "review");
  state.denied = ["review", "comparison", "patterns", "detail"];
  state.hold = false;
  await act(async () => { await selectionAttempt("study/next", {}); });
  assert.equal(pending.signal.aborted, true);
  assert.deepEqual(state.visible(), [false, false, false, false]);
  await act(async () => state.finish());
  assert.deepEqual(state.visible(), [false, false, false, false]);
  state.denied = [];
  await act(async () => { await commandAttempt("study/opening-line", {}); });
  assert.deepEqual(state.visible(), [true, true, true, true]);
});

test("remounted game review waits for the old fetch while patterns keep polling", async t => {
  const state = await fixture(t);
  const count = target => state.reads.filter(r => r.target === target).length;
  state.hold = true;
  await state.tick(5000);
  const pending = state.reads.findLast(r => r.target === "review");
  const before = count("review");
  const patterns = count("patterns");
  state.hold = false;
  await state.render(1);
  await state.render(2);
  await act(async () => { await selectionAttempt("study/next", {}); });
  assert.equal(pending.signal.aborted, true);
  assert.equal(count("review"), before);
  assert.ok(count("patterns") > patterns);
  state.denied = ["review"];
  await act(async () => state.finish());
  assert.equal(count("review"), before + 1);
  assert.equal(state.visible()[0], false);
  assert.equal(state.reads.findLast(r => r.target === "review").searchParams.has("known_basis"), false);
});

test("Games times out a retained comparison but waits for JSON settlement before polling again", async t => {
  const state = await fixture(t);
  const comparisons = () => state.reads.filter(r => r.target === "comparison");
  state.holdBody = true;
  await state.tick(5000);
  const pending = comparisons().at(-1);
  const count = comparisons().length;
  await state.tick(1000);
  assert.equal(pending.signal.aborted, true);
  assert.equal(state.visible()[1], false);
  state.holdBody = false;
  await state.tick(5000);
  assert.equal(comparisons().length, count);
  await act(async () => { await selectionAttempt("study/next", {}); });
  assert.equal(comparisons().length, count);
  state.denied = ["comparison"];
  await act(async () => state.finish());
  assert.equal(comparisons().length, count + 1);
  assert.equal(comparisons().at(-1).searchParams.has("known_result"), false);
  assert.deepEqual(state.visible(), [true, false, true, true]);
});

test("worker admission failure leaves a freshly authorized report available", async t => {
  const state = await fixture(t, { unavailableWorker: true });
  assert.equal(state.attempts, undefined);
  await act(async () => document.querySelector(".prepare-patterns").click());
  assert.equal(state.attempts, 1);
  assert.deepEqual(state.visible(), [true, true, true, true]);
});

test("contrast and puzzle changes invalidate reports without interpreting attempts", async t => {
  const state = await fixture(t);
  for (const path of ["study/contrast/practice", "study/contrast", "study/puzzle-move", "study/answer"]) {
    const count = state.reads.length;
    await act(async () => { await commandAttempt(path, {}); });
    assert.ok(state.reads.length > count, path);
    assert.deepEqual(state.visible(), [true, true, true, true]);
  }
});

for (const stage of ["fetch", "decode"]) for (const browse of [false, true]) {
  test(`${browse ? "Opening Browser" : "Puzzle library"} holds one physical page across hints and remount during ${stage}`, async t => {
    const { Tactics, OpeningBrowser, document, window, root, cleanup } = await mountFixture();
    window.matchMedia = () => Object.assign(new EventTarget(), { matches: true });
    t.after(installBoardGeometry(window));
    const listeners = new Set();
    const globals = {
      requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
      HTMLElement: window.HTMLElement, ResizeObserver: class { observe() {} disconnect() {} },
      BroadcastChannel: class {
        constructor() { listeners.add(this); }
        close() { listeners.delete(this); }
      },
    };
    const original = Object.getOwnPropertyDescriptors(globalThis);
    t.after(async () => {
      await cleanup();
      for (const key of Object.keys(globals)) {
        if (original[key]) Object.defineProperty(globalThis, key, original[key]);
        else delete globalThis[key];
      }
      assert.equal(listeners.size, 0);
    });
    Object.assign(globalThis, globals);
    const first = Array.from({ length: 100 }, (_, i) => ({ id: String(i), name: "Puzzle " + i }));
    const reads = [];
    const held = Promise.withResolvers();
    const page = browse ? { kind: "page", disclosure_basis: "fresh", books: [] } : [{ id: "new", name: "Current puzzle" }];
    t.mock.method(globalThis, "fetch", async (path, { signal, body }) => {
      if (path === "/api/context") return Response.json({ dataset: "profile" });
      if (!(browse ? path === "/api/openings/browse" : path.startsWith("/api/tactics"))) {
        return Response.json({ status: "unavailable" });
      }
      reads.push({ path, signal, moves: body && JSON.parse(body).moves });
      if (!browse && reads.length === 1) return Response.json(first);
      if (reads.length === (browse ? 1 : 2)) {
        return stage === "fetch" ? held.promise : { ok: true, json: () => held.promise };
      }
      return Response.json(page);
    });
    const mount = () => act(async () => root.render(createElement(browse ? OpeningBrowser : Tactics, {
      sounds: { cancel() {}, play() {} }, libraryJump: { tab: "library" }, onLibraryJump() {},
    })));
    const debounce = async () => {
      if (browse) await act(() => new Promise(resolve => setTimeout(resolve, 100)));
    };
    await mount();
    await debounce();
    if (!browse) {
      await act(async () => [...document.querySelectorAll("button")].find(b => b.textContent === "Load more").click());
      assert.equal(reads.at(-1).path, "/api/tactics?after=99");
    }
    const count = browse ? 1 : 2;
    assert.equal(reads.length, count);
    for (let i = 0; i < 6; i++) {
      await act(async () => { for (const channel of [...listeners]) channel.onmessage?.({}); });
      await debounce();
    }
    assert.ok(reads[count - 1].signal.aborted);
    assert.equal(reads.length, count);
    await act(async () => root.render(null));
    await mount();
    await debounce();
    if (browse) {
      await act(async () => playBoardMove(window, document.querySelector('[aria-label="Interactive chessboard"]'), "a2a3"));
      await act(() => new Promise(resolve => setTimeout(resolve, 5)));
      await debounce();
    }
    assert.equal(reads.length, count);
    await act(async () => held.resolve(stage === "fetch" ? Response.json(page) : page));
    assert.equal(reads.length, count + 1);
    if (browse) assert.deepEqual(reads.at(-1).moves, ["a2a3"]);
    else {
      assert.equal(reads.at(-1).path, "/api/tactics");
      assert.match(document.body.textContent, /Current puzzle/);
    }
  });
}

test("Saved puzzle preview drops a captured answer and restores only the reauthorized selection", async t => {
  const { Tactics, document, window, root, cleanup } = await mountFixture();
  window.matchMedia = () => Object.assign(new EventTarget(), { matches: true });
  t.after(installBoardGeometry(window));
  globalThis.requestAnimationFrame = callback => setTimeout(() => callback(performance.now()), 0);
  globalThis.cancelAnimationFrame = clearTimeout;
  t.after(cleanup);
  const puzzle = { id: "capture", name: "Queen capture",
    route: { fen: "4k3/8/8/3q4/4P3/8/8/6K1 w - - 0 1", moves: ["e4d5"] } };
  const listeners = new Set();
  const original = globalThis.BroadcastChannel;
  globalThis.BroadcastChannel = class {
    constructor() { listeners.add(this); }
    close() { listeners.delete(this); }
  };
  t.after(() => { globalThis.BroadcastChannel = original; });
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const pages = [];
  let blind = true;
  const signal = () => act(async () => {
    for (const channel of [...listeners]) channel.onmessage?.({});
  });
  t.mock.method(globalThis, "fetch", async path => {
    assert.ok(path.startsWith("/api/tactics"));
    pages.push(path);
    if (path.includes("after=")) return Response.json([]);
    const rows = [blind ? { id: puzzle.id, withheld: true } : puzzle, { id: "safe", name: "Other puzzle" },
      ...Array.from({ length: 98 }, (_, i) => ({ id: "extra" + i, name: "Extra " + i }))];
    return Response.json(blind ? rows.map(row => ({ ...row, disclosure_basis: "protected" })) : rows);
  });
  await act(async () => root.render(createElement(Tactics, {
    sounds: { cancel() {}, play() {} }, captured: puzzle, libraryJump: { id: puzzle.id, tab: "library" }, onLibraryJump() {},
  })));
  assert.doesNotMatch(document.body.textContent, /Queen capture/);
  assert.match(document.body.textContent, /Other puzzle/);
  const more = () => [...document.querySelectorAll("button")].find(item => item.textContent === "Load more");
  await act(async () => more().click());
  assert.ok(pages.at(-1).includes("after=extra97"));
  assert.equal(more(), undefined);
  assert.doesNotMatch(document.body.textContent, /Queen capture/);
  blind = false;
  await act(async () => { t.mock.timers.tick(5000); });
  assert.equal(pages.at(-1), "/api/tactics");
  assert.ok([...document.querySelectorAll("h2")].some(h => h.textContent === puzzle.name),
    "ending a page at 100 must not lose the disclosure basis when a peer hint is missed");
  blind = true;
  await signal();
  assert.doesNotMatch(document.body.textContent, /Queen capture/);
  blind = false;
  await signal();
  assert.match(document.body.textContent, /Queen capture/);
  assert.ok(document.querySelector("h2") && [...document.querySelectorAll("h2")].some(h => h.textContent === puzzle.name));
  blind = true;
  await signal();
  assert.doesNotMatch(document.body.textContent, /Queen capture/);
  assert.match(document.body.textContent, /Other puzzle/);
});

test("an unfinished Practice prefix clears on Study invalidation and returns by addressed GET only", async t => {
  const { PuzzleBoard, document, window, root, cleanup } = await mountFixture();
  window.matchMedia = () => Object.assign(new EventTarget(), { matches: true });
  t.after(installBoardGeometry(window));
  globalThis.requestAnimationFrame = callback => setTimeout(() => callback(performance.now()), 0);
  globalThis.cancelAnimationFrame = clearTimeout;
  t.after(cleanup);
  const listeners = new Set();
  const original = globalThis.BroadcastChannel;
  globalThis.BroadcastChannel = class {
    constructor(name) { if (name === "tempo-opening-disclosure") listeners.add(this); }
    close() { listeners.delete(this); }
  };
  t.after(() => { globalThis.BroadcastChannel = original; });
  const signal = () => act(async () => {
    for (const channel of [...listeners]) channel.onmessage?.({ data: "changed" });
  });
  const board = new Chess();
  board.move("e4");
  board.move("e5");
  const view = { dataset: "test", mode: "practice", play: 24, puzzle: "a", color: "white",
    fen: board.fen(), last_move: "e7e5", legal: board.moves({ verbose: true }).map(move => move.lan),
    step: 2, result: null, solution: null };
  let blind = true;
  const requests = [];
  t.mock.method(globalThis, "fetch", async (path, options) => {
    requests.push([path, options?.method ?? "GET"]);
    return blind ? Response.json({ code: "opening_answer_withheld", error: "Finish Study" }, { status: 409 })
      : Response.json(view);
  });
  await act(async () => root.render(createElement(PuzzleBoard, {
    scope: "game-puzzles", view, sounds: { play() {}, cancel() {} }, onView() {},
  })));
  assert.ok(document.querySelector(".board-shell"));
  await signal();
  assert.equal(!!document.querySelector(".board-shell"), false);
  assert.match(document.body.textContent, /Finish the active Study exercise/);
  blind = false;
  await signal();
  assert.ok(document.querySelector(".board-shell"));
  assert.deepEqual(requests, Array(2).fill(["/api/tactics/plays/24", "GET"]));
});

test("waiting for an obsolete workspace delivery consumes the read deadline", async t => {
  const { readWorkspaceView } = await import("./src/api.js");
  const first = new AbortController();
  const second = new AbortController();
  const path = "study/card-analysis?dataset=old&kind=tactic&id=1";
  let release;
  const held = new Promise(resolve => { release = resolve; });
  const transport = t.mock.method(globalThis, "fetch", () => held);
  const old = readWorkspaceView(path, first.signal).catch(error => error.name);
  first.abort();
  assert.equal(await old, "AbortError");
  const waiting = readWorkspaceView(path, second.signal).catch(error => error.name);
  let timer;
  try {
    const guard = new Promise(resolve => { timer = setTimeout(() => resolve("still blocked"), 1500); });
    assert.equal(await Promise.race([waiting, guard]), "TimeoutError");
    assert.equal(transport.mock.callCount(), 1);
  } finally {
    clearTimeout(timer);
    second.abort();
    release(Response.json({}));
    await waiting;
  }
});

test("a short Browse admission deadline leaves another profile free to read", async t => {
  const { readWorkspaceView } = await import("./src/api.js");
  const held = Promise.withResolvers();
  const starts = [];
  t.mock.method(globalThis, "fetch", async (path, { body }) => {
    starts.push(JSON.parse(body));
    return starts.length === 1 ? held.promise : Response.json({ kind: "page" });
  });
  const read = (dataset, moves, timeoutMs) => readWorkspaceView("openings/browse", new AbortController().signal, {
    key: "openings/browse:" + dataset, data: { dataset, moves }, timeoutMs,
  });
  const first = read("old", [], 1000);
  try {
    const expired = assert.rejects(read("old", ["e2e4"], 25), { name: "TimeoutError" });
    assert.deepEqual(await read("new", [], 1000), { kind: "page" });
    await expired;
    assert.deepEqual(starts, [{ dataset: "old", moves: [] }, { dataset: "new", moves: [] }]);
  } finally {
    held.resolve(Response.json({ kind: "page" }));
    await first;
  }
});

test("a suspended admission cannot send a request after the wall deadline", async t => {
  const { readWorkspaceView } = await import("./src/api.js");
  const held = Promise.withResolvers();
  const transport = t.mock.method(globalThis, "fetch", () => held.promise);
  const now = Date.now();
  const first = readWorkspaceView("openings/browse", new AbortController().signal);
  const second = readWorkspaceView("openings/browse", new AbortController().signal);
  t.mock.method(Date, "now", () => now + 2000);
  held.resolve(Response.json({}));
  await first;
  await assert.rejects(second, { name: "TimeoutError" });
  assert.equal(transport.mock.callCount(), 1);
});
