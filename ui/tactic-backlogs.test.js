import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement, useState } from "react";
import { createRoot } from "react-dom/client";
import { Chess } from "chess.js";
import { installBoardGeometry } from "./board-fixture.js";

function puzzleJournal() {
  const entries = new Map();
  const failedDeletes = new Set();
  const heldDeletes = [];
  let holdStartDeletes = false;
  let writeTail = Promise.resolve();
  let puzzleVersion = 1;
  function compare(left, right) {
    for (let i = 0; i < Math.min(left.length, right.length); i++) {
      if (left[i] === right[i]) continue;
      if (Array.isArray(left[i])) return 1;
      if (Array.isArray(right[i])) return -1;
      return left[i] < right[i] ? -1 : 1;
    }
    return left.length - right.length;
  }
  const IDBKeyRange = {
    bound: (first, last, openFirst, openLast) => ({ first, last, openFirst, openLast }),
    only: value => {
      assert.ok(value.every(item => typeof item === "string" || typeof item === "number"), "IndexedDB keys use valid key types");
      return { only: value };
    },
  };
  const indexedDB = {
    cmp: compare,
    open(name, version) {
      const request = { result: {
        close() {},
        transaction(_store, mode) {
          let release;
          const ready = mode === "readwrite" ? writeTail : Promise.resolve();
          if (mode === "readwrite") writeTail = new Promise(resolve => { release = resolve; });
          let count = 0;
          let finished = false;
          let snapshot;
          function finish(aborted = false) {
            if (finished) return;
            finished = true;
            if (aborted && snapshot) { entries.clear(); for (const [key, value] of snapshot) entries.set(key, value); }
            if (aborted) tx.onabort?.(); else tx.oncomplete?.();
            release?.();
          }
          const tx = { objectStore() { return store; }, abort() { finish(true); } };
          function schedule(request, run) {
            count++;
            ready.then(() => queueMicrotask(() => {
              if (finished) return;
              if (mode === "readwrite" && !snapshot) snapshot = new Map(entries);
              try { request.result = run(); request.onsuccess?.(); }
              catch (error) { tx.error = error; finish(true); return; }
              if (--count === 0) finish();
            }));
          }
          function call(run) {
            const request = {};
            schedule(request, run);
            return request;
          }
          function matching({ first, last, openFirst, openLast }) {
            return [...entries.values()].filter(({ key }) => compare(key, first) >= (openFirst ? 1 : 0) &&
              compare(key, last) <= (openLast ? -1 : 0)).sort((a, b) => compare(a.key, b.key));
          }
          const store = {
            get: key => call(() => entries.get(JSON.stringify(key))?.command),
            getAll: (range, limit) => call(() => matching(range).slice(0, limit).map(row => row.command)),
            getAllKeys: (range, limit) => call(() => matching(range).slice(0, limit).map(row => row.key)),
            add: (command, key) => call(() => {
              if (entries.has(JSON.stringify(key))) throw new Error("ConstraintError");
              return entries.set(JSON.stringify(key), { command, key });
            }),
            put: (command, key) => call(() => entries.set(JSON.stringify(key), { command, key })),
            delete: key => {
              if (holdStartDeletes && key[0] === "game-puzzles" && key[2] === "start") {
                const request = {};
                count++;
                heldDeletes.push(() => ready.then(() => queueMicrotask(() => {
                  if (finished) return;
                  if (mode === "readwrite" && !snapshot) snapshot = new Map(entries);
                  request.result = entries.delete(JSON.stringify(key));
                  request.onsuccess?.();
                  if (--count === 0) finish();
                })));
                return request;
              }
              if (failedDeletes.has(JSON.stringify(key))) {
                const request = {};
                ready.then(() => queueMicrotask(() => tx.abort()));
                return request;
              }
              return call(() => entries.delete(JSON.stringify(key)));
            },
            openCursor(range) {
              const request = {};
              let offset = 0;
              function step() {
                schedule(request, () => {
                  const row = matching(range)[offset++];
                  return row ? { value: row.command, primaryKey: row.key, continue: step } : null;
                });
              }
              step();
              return request;
            },
          };
          return tx;
        },
      } };
      queueMicrotask(() => {
        if (name === "tempo-puzzle-command-journal" && version > puzzleVersion) {
          request.onupgradeneeded?.({ oldVersion: puzzleVersion });
          puzzleVersion = version;
        }
        request.onsuccess();
      });
      return request;
    },
  };
  indexedDB.seed = (key, command) => entries.set(JSON.stringify(key), { key, command });
  indexedDB.failDelete = key => failedDeletes.add(JSON.stringify(key));
  indexedDB.clear = () => { entries.clear(); failedDeletes.clear(); };
  indexedDB.holdStartCleanup = () => { holdStartDeletes = true; };
  indexedDB.heldStartCleanups = () => heldDeletes.length;
  indexedDB.releaseStartCleanups = () => { holdStartDeletes = false; for (const release of heldDeletes.splice(0)) release(); };
  indexedDB.entries = () => [...entries.values()];
  indexedDB.version = () => puzzleVersion;
  return { indexedDB, IDBKeyRange };
}

test("game puzzle Start reservation reuses retained intents and serializes concurrent tabs", async () => {
  const { outputFiles: [bundle] } = await build({
    stdin: { contents: 'export { reserveGamePuzzleStart, resolvePuzzleCommand } from "./src/puzzle-journal.js";',
      resolveDir: fileURLToPath(new URL(".", import.meta.url)) },
    bundle: true, platform: "node", format: "cjs", write: false,
  });
  const journal = puzzleJournal();
  const session = new Map();
  const globals = { ...journal, sessionStorage: { getItem: key => session.get(key) ?? null,
    removeItem: key => session.delete(key) } };
  const previous = Object.getOwnPropertyDescriptors(globalThis);
  for (const [key, value] of Object.entries(globals)) Object.defineProperty(globalThis, key, { value, configurable: true });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const { reserveGamePuzzleStart, resolvePuzzleCommand } = module.exports;
  const make = (puzzle, request, revision = "r1") => ({ kind: "start", entry: { puzzle, revision }, intent: {
    dataset: "dataset", puzzle, revision, practice: true, request,
  } });
  const key = command => ["game-puzzles", "dataset", "start", command.intent.request];
  const prior = make("same", "11111111-1111-1111-1111-111111111111");
  const other = make("other", "22222222-2222-2222-2222-222222222222");
  try {
    // The retained v1 journal remains readable by still-loaded tabs.
    journal.indexedDB.seed(key(prior), prior);
    journal.indexedDB.seed(key(other), other);
    const result = await reserveGamePuzzleStart(make("same", "33333333-3333-3333-3333-333333333333"));
    assert.deepEqual(result, prior, "same target reuses its exact retained request");
    assert.equal(journal.indexedDB.version(), 1, "the shared journal schema is not upgraded");
    const fresh = make("new", "44444444-4444-4444-4444-444444444444");
    assert.deepEqual(await reserveGamePuzzleStart(fresh), fresh, "unrelated Start does not gate the new target");
    const first = make("concurrent", "55555555-5555-5555-5555-555555555555");
    const second = make("concurrent", "66666666-6666-6666-6666-666666666666");
    const [one, two] = await Promise.all([reserveGamePuzzleStart(first), reserveGamePuzzleStart(second)]);
    assert.deepEqual(one, two, "concurrent reservations reuse one exact request");
    assert.equal(journal.indexedDB.entries().filter(row => row.command.intent?.puzzle === "concurrent").length, 1);
    const concurrentTarget = ["game-puzzle-start-target", "dataset", "concurrent", "r1"];
    const duplicate = make("concurrent", "cccccccc-cccc-cccc-cccc-cccccccccccc");
    journal.indexedDB.seed(key(duplicate), duplicate);
    await resolvePuzzleCommand("game-puzzles", duplicate);
    assert.equal(journal.indexedDB.entries().find(row => JSON.stringify(row.key) === JSON.stringify(concurrentTarget)).command.request,
      one.intent.request, "settling another Start cannot delete this target's marker");
    await resolvePuzzleCommand("game-puzzles", one);
    assert.ok(!journal.indexedDB.entries().some(row => JSON.stringify(row.key) === JSON.stringify(concurrentTarget)),
      "settling the indexed Start clears its marker atomically");
    const rollback = make("rollback", "eeeeeeee-eeee-eeee-eeee-eeeeeeeeeeee");
    await reserveGamePuzzleStart(rollback);
    journal.indexedDB.failDelete(key(rollback));
    await assert.rejects(() => resolvePuzzleCommand("game-puzzles", rollback));
    assert.ok(journal.indexedDB.entries().some(row => JSON.stringify(row.key) === JSON.stringify(key(rollback))),
      "failed cleanup retains the addressed command");
    assert.ok(journal.indexedDB.entries().some(row => JSON.stringify(row.key) === JSON.stringify(
      ["game-puzzle-start-target", "dataset", "rollback", "r1"])),
      "failed cleanup also retains its marker in the same transaction");
    const staleTarget = ["game-puzzle-start-target", "dataset", "stale", "r1"];
    journal.indexedDB.seed(staleTarget, { request: "00000000-0000-0000-0000-000000000000" });
    const stale = make("stale", "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa");
    assert.deepEqual(await reserveGamePuzzleStart(stale), stale, "a stale old-tab marker is reclaimed atomically");
    assert.equal(journal.indexedDB.entries().find(row => JSON.stringify(row.key) === JSON.stringify(staleTarget)).command.request,
      stale.intent.request);
    journal.indexedDB.clear();
    for (let number = 1; number <= 9; number++) {
      const id = String(number).padStart(8, "0") + "-0000-0000-0000-000000000000";
      const old = make("unrelated-" + number, id);
      journal.indexedDB.seed(key(old), old);
    }
    const overflow = make("overflow", "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb");
    await assert.rejects(() => reserveGamePuzzleStart(overflow), /could not be safely checked/);
    assert.equal(journal.indexedDB.entries().length, 9, "overflow does not write an unsafe new request");
    const indexed = make("overflow", "dddddddd-dddd-dddd-dddd-dddddddddddd");
    journal.indexedDB.seed(key(indexed), indexed);
    journal.indexedDB.seed(["game-puzzle-start-target", "dataset", "overflow", "r1"], { request: indexed.intent.request });
    assert.deepEqual(await reserveGamePuzzleStart(overflow), indexed, "an addressed marker avoids the bounded legacy scan");
    journal.indexedDB.clear();
    const legacy = make("legacy", "77777777-7777-7777-7777-777777777777");
    session.set("tempo.lichess.v1.game-puzzles", JSON.stringify(legacy));
    assert.deepEqual(await reserveGamePuzzleStart(make("legacy", "88888888-8888-8888-8888-888888888888")), legacy);
    assert.equal(session.has("tempo.lichess.v1.game-puzzles"), false);
    session.set("tempo.lichess.v1.game-puzzles", "{");
    await assert.rejects(() => reserveGamePuzzleStart(make("unknown", "99999999-9999-9999-9999-999999999999")),
      /saved puzzle start could not be identified/);
    assert.ok(!journal.indexedDB.entries().some(row => row.command.intent?.puzzle === "unknown"));
  } finally {
    for (const [key, value] of Object.entries(globals)) {
      if (previous[key]) Object.defineProperty(globalThis, key, previous[key]);
      else delete globalThis[key];
    }
  }
});

test("a held unrelated Start does not block an exact game-puzzle jump", async t => {
  const { outputFiles: [bundle] } = await build({
    stdin: { contents: 'export { GamePuzzleCollection } from "./src/game_puzzles.jsx";',
      resolveDir: fileURLToPath(new URL(".", import.meta.url)) },
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"],
    loader: { ".svg": "dataurl" }, write: false,
  });
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => Object.assign(new EventTarget(), { matches: true });
  t.after(installBoardGeometry(window));
  const saved = new Map();
  const storage = { getItem: key => saved.get(key) ?? null, setItem: (key, value) => saved.set(key, value),
    removeItem: key => saved.delete(key) };
  const journal = puzzleJournal();
  const globals = { window, document, sessionStorage: storage, localStorage: storage, ...journal,
    IS_REACT_ACT_ENVIRONMENT: true, requestAnimationFrame: callback => setTimeout(() => callback(performance.now()), 0),
    cancelAnimationFrame: clearTimeout };
  const previous = Object.getOwnPropertyDescriptors(globalThis);
  for (const [key, value] of Object.entries(globals)) Object.defineProperty(globalThis, key, { value, configurable: true });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const dataset = "game-start-recovery";
  const entry = puzzle => ({ dataset, puzzle, revision: "r1", game: puzzle, ply: 3,
    found: false, motif: "Fork", first_piece: "queen", played_day: "2025-01-01" });
  const oldEntry = entry("old");
  const target = entry("target");
  const old = { kind: "start", entry: oldEntry, intent: { dataset, puzzle: "old", revision: "r1", practice: true,
    request: "11111111-1111-1111-1111-111111111111" } };
  journal.indexedDB.seed(["game-puzzles", dataset, "start", old.intent.request], old);
  const board = new Chess("7k/5Q2/6K1/8/8/8/8/8 w - - 0 1");
  const view = { dataset, mode: "practice", play: 42, puzzle: "target", color: "white", fen: board.fen(),
    legal: board.moves({ verbose: true }).map(move => move.lan), step: 0, result: null, solution: null, last_move: null };
  const calls = [];
  let release;
  t.mock.method(globalThis, "fetch", async (path, options) => {
    if (path === "/api/context") return Response.json({ dataset });
    if (path.startsWith("/api/tactics/game-puzzles?")) return Response.json({ dataset, rows: [], motifs: [], next: null });
    if (path.startsWith("/api/tactics/game-puzzles/archive?")) return Response.json({ phase: "idle", revision: 0 });
    if (path === "/api/tactics/game-puzzles/start") {
      const intent = JSON.parse(options.body);
      calls.push(intent);
      if (intent.puzzle === "old") return new Promise(resolve => { release = () => resolve(
        Response.json({ error: "temporary failure" }, { status: 503 })); });
      return Response.json(view);
    }
    throw new Error("Unexpected request " + path);
  });
  const root = createRoot(document.querySelector("main"));
  let settled = 0;
  try {
    journal.indexedDB.holdStartCleanup();
    await act(async () => root.render(createElement(module.exports.GamePuzzleCollection, {
      startAt: target, sounds: { play() {}, cancel() {} }, onJumpSettled: () => settled++, openGame() {},
    })));
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 30)); });
    assert.ok(calls.some(intent => intent.puzzle === "old"), "unrelated saved Start is retried");
    assert.ok(calls.some(intent => intent.puzzle === "target"), "exact jump starts while old Start is held");
    assert.equal(settled, 1, "accepted jump is visible before optional receipt cleanup completes");
    assert.ok(journal.indexedDB.heldStartCleanups() > 0, "the cleanup transaction is actually held");
    journal.indexedDB.releaseStartCleanups();
    await act(async () => { release(); await new Promise(resolve => setImmediate(resolve)); });
    assert.ok(journal.indexedDB.entries().some(row => row.command.intent.request === old.intent.request),
      "uncertain old request remains durable");
  } finally {
    journal.indexedDB.releaseStartCleanups();
    await act(async () => root.unmount());
    for (const [key] of Object.entries(globals)) {
      if (previous[key]) Object.defineProperty(globalThis, key, previous[key]);
      else delete globalThis[key];
    }
  }
});

test("mounted Tactics keeps schedule and blind game practice independent and recovers exact commands", async t => {
  const { outputFiles: [bundle] } = await build({
    stdin: {
      contents: `export { Tactics } from "./src/library.jsx";
                 export { Notifications } from "./src/notifications.jsx";`,
      resolveDir: fileURLToPath(new URL(".", import.meta.url)),
    },
    bundle: true,
    platform: "node",
    format: "cjs",
    external: ["react", "react-dom"],
    loader: { ".svg": "dataurl" },
    write: false,
  });
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => Object.assign(new EventTarget(), { matches: true });
  t.after(installBoardGeometry(window));
  const data = new Map();
  const storage = { getItem: key => data.get(key) ?? null, setItem: (key, value) => data.set(key, value),
    removeItem: key => data.delete(key) };
  const globals = {
    window, document, sessionStorage: storage, localStorage: storage, ...puzzleJournal(),
    IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: callback => setTimeout(() => callback(performance.now()), 0),
    cancelAnimationFrame: clearTimeout,
  };
  const previous = Object.getOwnPropertyDescriptors(globalThis);
  for (const [name, value] of Object.entries(globals)) {
    Object.defineProperty(globalThis, name, { value, configurable: true });
  }
  const root = createRoot(document.querySelector("main"));
  try {
    const module = { exports: {} };
    new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
    const { Tactics, Notifications } = module.exports;
    const dataset = "tactic-backlog-fixture";
    const card = {
      dataset, attempt: 12, activity_mode: "single_answer", kind: "tactic", result: null,
      fen: "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1",
      color: "white", legal: ["e2e4"],
    };
    const found = { puzzle: "game-puzzle:one", revision: "first", game: "game-1", ply: 7,
      found: true, motif: "Mate in 1", first_piece: "queen", played_day: "2022-01-01" };
    const following = { ...found, puzzle: "game-puzzle:two", game: "game-2", motif: "Hanging piece", first_piece: "rook", ply: 11 };
    const board = new Chess("7k/5Q2/6K1/8/8/8/8/8 w - - 0 1");
    const gameView = { dataset, mode: "practice", play: 73, puzzle: found.puzzle, color: "white",
      fen: board.fen(), legal: board.moves({ verbose: true }).map(move => move.lan),
      step: 0, result: null, solution: null, last_move: null };
    const exchangeBoard = new Chess("6k1/8/4p3/3q4/8/8/8/3R2K1 w - - 0 1");
    const exchangeView = { ...gameView, puzzle: following.puzzle, play: 74, fen: exchangeBoard.fen(),
      legal: exchangeBoard.moves({ verbose: true }).map(move => move.lan) };
    const alternativeBoard = new Chess("6k1/8/4pn2/2pb4/4PN2/8/8/3R2K1 w - - 0 1");
    const alternativeFen = alternativeBoard.fen();
    const alternativeMoves = ["e4d5", "f6d5", "f4d5"];
    for (const move of alternativeMoves) alternativeBoard.move(move);
    const alternativeView = { ...exchangeView, fen: alternativeBoard.fen(), step: 3,
      legal: [], result: { rating: "Good" }, last_move: alternativeMoves.at(-1),
      solution: { fen: alternativeFen, moves: alternativeMoves } };
    let alternativeFinish = false;
    let active = null;
    let lost = true;
    let lostNext = true;
    let archivePaused = false;
    let predecessorSettled = false;
    let holdUnrelated = true;
    let releaseUnrelated;
    let holdOldStart = false;
    let releaseOldStart;
    let holdTargetStart = false;
    let releaseTargetStart;
    const requests = [];
    const opened = [];
    t.mock.method(globalThis, "fetch", async (path, options) => {
      const method = options?.method ?? "GET";
      const body = options?.body ? JSON.parse(options.body) : undefined;
      requests.push(body ? { method, path, body } : { method, path });
      if (path.startsWith("/api/tactics/game-puzzles?")) {
        const params = new URLSearchParams(path.split("?")[1]);
        const motifs = ["Hanging piece", "Mate in 1", "Skewer"];
        const rows = [found, following].filter(entry =>
          (params.get("filter") !== "missed") &&
          (!params.has("motif") || entry.motif === params.get("motif")) &&
          (!params.has("piece") || entry.first_piece === params.get("piece")) &&
          (!params.has("from") || entry.played_day >= params.get("from")) &&
          (!params.has("through") || entry.played_day <= params.get("through")));
        const next = params.get("motif") === "Hanging piece" && !params.has("after") ? "older" : null;
        return Response.json({ dataset, rows, motifs, next });
      }
      switch (path) {
        case "/api/context":
          return Response.json({ dataset });
        case "/api/tactics/packs":
          return Response.json({ dataset, revision: null, themes: [] });
        case "/api/tactics":
          return Response.json([{ id: "personal-tactic", name: "Saved personal puzzle" }]);
        case "/api/tactics/game-puzzles/start":
          assert.equal(body.practice, true);
          if (body.puzzle === "game-puzzle:old") {
            if (holdOldStart) return new Promise(resolve => { releaseOldStart = () => resolve(
              Response.json({ error: "Unrelated start unavailable" }, { status: 503 })); });
            return Response.json({ error: "Unrelated start unavailable" }, { status: 503 });
          }
          if (body.puzzle === following.puzzle) {
            if (holdTargetStart) return new Promise(resolve => { releaseTargetStart = () => resolve(Response.json(exchangeView)); });
            if (lostNext) {
              lostNext = false;
              return Response.json({ error: "Lost next start" }, { status: 503 });
            }
            return Response.json(alternativeFinish ? alternativeView : exchangeView);
          }
          assert.equal(body.puzzle, found.puzzle);
          return Response.json(gameView);
        case "/api/tactics/demonstrations/74?dataset=" + dataset:
          return Response.json(alternativeFinish ? { gain: 3, moves: ["e4d5", "f6d5", "d1d5"] }
            : { gain: 4, moves: ["d1d5", "e6d5"] });
        case "/api/tactics/plays/73":
          return Response.json(gameView);
        case "/api/tactics/plays/move":
          if (body.play === 999) {
            if (holdUnrelated) return new Promise(resolve => { releaseUnrelated = () => resolve(
              Response.json({ error: "Unrelated recovery failed" }, { status: 503 })); });
            return Response.json({ error: "Unrelated recovery failed" }, { status: 503 });
          }
          if (body.play >= 100 && body.play <= 108) {
            // A defective cursor could loop forever. Hold the 17th request so
            // the assertion can report the missing ninth receipt deterministically.
            if (requests.filter(request => request.path === "/api/tactics/plays/move" &&
                request.body.play >= 100 && request.body.play <= 108).length > 16) return new Promise(() => {});
            return Response.json({ ...gameView, play: body.play,
              legal: [], result: { rating: "Again" }, solution: { fen: board.fen(), moves: ["f7g7"] },
              before_fen: board.fen() });
          }
          if (body.play === 74) return Response.json({ ...exchangeView, legal: [], result: { rating: "Again" },
            solution: { fen: exchangeBoard.fen(), moves: ["d1d5"] }, before_fen: exchangeBoard.fen(), payoff: true });
          if (lost) {
            lost = false;
            return Response.json({ error: "Lost delivery" }, { status: 503 });
          }
          return Response.json({ ...gameView, legal: [], result: { rating: "Again", game_study: "review_queued" },
            solution: { fen: board.fen(), moves: ["f7g7"] }, before_fen: board.fen(), payoff: true });
        case "/api/tactics/game-puzzles/archive":
          if (!archivePaused) {
            archivePaused = true;
            return Response.json({ error: "Lost archive delivery" }, { status: 503 });
          }
          return Response.json({ revision: 1, paused: true });
        case "/api/tactics/game-puzzles/archive?dataset=" + dataset:
          if (predecessorSettled) return Response.json({ phase: "previous", revision: 1, retained_controls: false });
          return archivePaused
            ? Response.json({ error: "Status unavailable" }, { status: 503 })
            : Response.json({ phase: "qualifying", revision: 0 });
        case "/api/study":
          return Response.json(active);
        case "/api/study/next?source=captured":
          return Response.json(null);
        case "/api/study/next?source=games":
          active = card;
          return Response.json(active);
        default:
          if (path.startsWith("/api/move-glyphs/puzzle/")) return Response.json(null);
          assert.fail("Unexpected request " + path);
      }
    });
    const button = label => [...document.querySelectorAll("button")].find(el => el.textContent === label);
    const flush = () => act(() => new Promise(resolve => setImmediate(resolve)));
    const click = async label => {
      assert.ok(button(label), label);
      await act(async () => { button(label).click(); });
      await flush();
    };
    const change = async (selector, value) => {
      const element = document.querySelector(selector);
      assert.ok(element, selector);
      await act(async () => {
        Object.defineProperty(element, "value", { value, configurable: true });
        element.dispatchEvent(new window.Event("change", { bubbles: true }));
        delete element.value;
      });
      await flush();
    };
    const themeSelect = "section[aria-label='Game puzzle collection'] select:first-child";
    const chooseTheme = value => change(themeSelect, value);
    const reads = (...paths) => paths.map(path => ({ method: "GET", path }));
    const next = source => ({
      method: "POST", path: "/api/study/next?source=" + source, body: { after: null, dataset },
    });
    const sounds = { play() {}, cancel() {} };
    await act(async () => {
      root.render(createElement(Notifications, null, createElement(Tactics, { sounds, openGame: (...args) => opened.push(args) })));
    });
    await flush();
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 30)); });
    assert.doesNotMatch(document.body.textContent, /Unsupported puzzle recovery input/, "Pack recovery uses only its addressed journal contract");
    assert.deepEqual(requests.splice(0), reads("/api/tactics/packs", "/api/context"));

    const selected = () => document.querySelector('nav[aria-label="Tactics"] [aria-pressed=true]')?.textContent;
    assert.equal(selected(), "Packs");
    await click("Puzzle library");
    assert.equal(selected(), "Puzzle library");
    assert.deepEqual(requests.splice(0), reads("/api/tactics"));
    assert.ok(button("Saved personal puzzle"));

    await click("Captured");
    assert.deepEqual(requests.splice(0), [...reads("/api/study", "/api/context"), next("captured")]);
    assert.match(document.body.textContent, /No due or new puzzles are ready in this backlog/);

    await click("From your games");
    assert.deepEqual(requests.splice(0).map(request => request.path).sort(), [
      "/api/context", "/api/tactics/game-puzzles?dataset=" + dataset,
      "/api/tactics/game-puzzles/archive?dataset=" + dataset,
    ].sort());
    assert.doesNotMatch(document.body.textContent, /Hanging piece|Mate in 1/);
    assert.equal(document.querySelectorAll(".puzzle-row").length, 2);
    await click("Show themes and pieces");
    assert.ok([...document.querySelector(themeSelect).options].some(option => option.value === "Skewer"));
    await chooseTheme("Hanging piece");
    assert.equal(document.querySelectorAll(".puzzle-row").length, 1);
    assert.match(document.querySelector(".puzzle-row").textContent, /Hanging piece · RookFoundMove 6/);
    await click("Next page");
    assert.match(requests.at(-1).path, /motif=Hanging\+piece&after=older$/);
    await click("Found");
    assert.match(requests.at(-1).path, /filter=found&motif=Hanging\+piece$/);
    await change("label:nth-of-type(2) select", "rook");
    assert.match(requests.at(-1).path, /filter=found&motif=Hanging\+piece&piece=rook$/);
    await click("Missed");
    assert.match(document.body.textContent, /No playable game puzzles match/);
    await click("All");
    await click("Hide themes and pieces");
    assert.doesNotMatch(document.body.textContent, /Hanging piece|Mate in 1/);
    assert.equal(document.querySelectorAll(".puzzle-row").length, 2);
    await click("Show themes and pieces");
    assert.deepEqual(requests.splice(0), reads(
      "/api/tactics/game-puzzles?dataset=" + dataset + "&motif=Hanging+piece",
      "/api/tactics/game-puzzles?dataset=" + dataset + "&motif=Hanging+piece&after=older",
      "/api/tactics/game-puzzles?dataset=" + dataset + "&filter=found&motif=Hanging+piece",
      "/api/tactics/game-puzzles?dataset=" + dataset + "&filter=found&motif=Hanging+piece&piece=rook",
      "/api/tactics/game-puzzles?dataset=" + dataset + "&filter=missed&motif=Hanging+piece&piece=rook",
      "/api/tactics/game-puzzles?dataset=" + dataset + "&motif=Hanging+piece&piece=rook",
      "/api/tactics/game-puzzles?dataset=" + dataset,
    ));
    await click("Pause archive qualification");
    assert.match(document.body.textContent, /Lost archive delivery/);
    await click("Retry");
    const archiveRequests = requests.splice(0);
    assert.deepEqual(archiveRequests, [
      { method: "POST", path: "/api/tactics/game-puzzles/archive",
        body: { dataset, revision: 0, paused: true } },
      { method: "POST", path: "/api/tactics/game-puzzles/archive",
        body: { dataset, revision: 0, paused: true } },
      ...reads("/api/tactics/game-puzzles/archive?dataset=" + dataset),
    ]);
    assert.match(document.body.textContent, /Archive pause accepted/);
    assert.match(document.body.textContent, /Archive status unavailable/);
    assert.equal(button("Retry"), undefined, "A failed status fetch cannot reopen an accepted command");
    predecessorSettled = true;

    await click("Scheduled Study");
    assert.deepEqual(requests.splice(0), [...reads("/api/study", "/api/context"), next("games")]);
    assert.match(document.body.textContent, /White to move/);
    assert.ok(button("Reveal answer"));

    await click("Captured");
    assert.deepEqual(requests, reads("/api/study"));
    assert.match(document.body.textContent, /Continuing your active Study card before the backlog/);
    assert.ok(button("Reveal answer"));

    requests.splice(0);
    await click("From your games");
    await click("Puzzles");
    assert.match(document.body.textContent, /Archive was scanned with an earlier detector/);
    assert.ok(button("Scan archive"));
    await click("Found");
    assert.doesNotMatch(document.body.textContent, /Hanging piece|Mate in 1/);
    await click("Game puzzleFoundMove 42022-01-01Practice →");
    assert.doesNotMatch(document.body.textContent, /Hanging piece|Mate in 1/);
    assert.ok(button("Reveal answer"));
    assert.equal(button("View source game"), undefined);
    assert.ok(!requests.some(request => request.path === "/api/tactics/plays"), "The pack entry point is independent");
    await click("Reveal answer");
    await click("Back to game puzzles");
    const moves = requests.filter(request => request.path === "/api/tactics/plays/move");
    assert.equal(moves.length, 2, "Returning to the collection recovers a move even after its play pointer is gone");
    assert.deepEqual(moves[0], moves[1]);
    await click("Show themes and pieces");
    await chooseTheme("Mate in 1");
    await click("Mate in 1 · QueenFoundMove 42022-01-01Practice →");
    await click("Reveal answer");
    assert.ok(button("View source game"));
    assert.match(document.body.textContent, /Queued for Study review/);
    assert.equal(button("Next puzzle"), undefined);
    await click("Back to game puzzles");
    await chooseTheme("");
    assert.ok(!requests.some(request => request.path.startsWith("/api/study/next")), "Tactics does not open or advance the Study session");
    assert.deepEqual(opened, []);

    await click("Mate in 1 · QueenFoundMove 42022-01-01Practice →");
    await click("Reveal answer");
    assert.ok(button("View source game"));
    assert.match(document.body.textContent, /Queued for Study review/);
    await click("Next puzzle");
    assert.ok(button("Next puzzle").disabled, "An unresolved next-puzzle start cannot be replaced");
    await click("Retry");
    const successors = requests.filter(request => request.path === "/api/tactics/game-puzzles/start" &&
      request.body.puzzle === following.puzzle);
    assert.equal(successors.length, 2);
    assert.deepEqual(successors[0], successors[1]);
    assert.equal(button("View source game"), undefined, "The next puzzle remains blind");

    await act(async () => root.render(null));
    storage.setItem("tempo.game-puzzle-play." + dataset, JSON.stringify({ play: 73, entry: found }));
    storage.setItem("tempo.lichess.v1.game-puzzles", JSON.stringify({ kind: "move", intent: {
      dataset, play: 999, step: 0, played: "e2e4",
    } }));
    const jump = { ...following, dataset };
    const renderJump = overlayOpen => act(async () => {
      root.render(createElement(Notifications, null, createElement(Tactics, {
        sounds, overlayOpen, openGame: (...args) => opened.push(args), gamePuzzleJump: jump,
      })));
    });
    requests.splice(0);
    await renderJump(false);
    await flush();
    assert.ok(requests.some(request => request.path === "/api/tactics/plays/move" && request.body.play === 999),
      "the unrelated saved move was actually retried");
    assert.ok(requests.some(request => request.path === "/api/tactics/game-puzzles/start" &&
      request.body.puzzle === following.puzzle && request.body.revision === following.revision),
      "a held unrelated move cannot block an exact jump");
    await act(async () => { releaseUnrelated(); await new Promise(resolve => setImmediate(resolve)); });
    holdUnrelated = false;
    assert.ok(!requests.some(request => request.path === "/api/tactics/plays/73"));
    await click("Reveal answer");
    assert.ok(!requests.some(request => request.path.includes("/demonstrations/")));
    let hidden = true;
    Object.defineProperty(document, "hidden", { configurable: true, get: () => hidden });
    try {
      await click("Review solution");
      assert.ok(!requests.some(request => request.path.includes("/demonstrations/")));
      hidden = false;
      await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
      await flush();
      assert.match(document.body.textContent, /Winning exchange · \+4 material/);
      const last = document.querySelector('[aria-label="Last position"]');
      assert.ok(last && !last.disabled);
      await act(async () => last.click());
      await renderJump(true);
      assert.match(document.querySelector('[aria-label="Solution review"]').textContent, /exd5/);
      assert.equal(requests.filter(request => request.path.includes("/demonstrations/")).length, 1);
    } finally {
      delete document.hidden;
    }

    await act(async () => root.render(null));
    storage.removeItem("tempo.game-puzzle-play." + dataset);
    alternativeFinish = true;
    await renderJump(false);
    await flush();
    await click("Review solution");
    await flush();
    assert.equal(requests.filter(request => request.path.includes("/demonstrations/")).length, 2);
    const alternativeReplay = document.querySelector('[aria-label="Solution review"]');
    assert.match(alternativeReplay.textContent, /Nxd5/);
    assert.doesNotMatch(alternativeReplay.textContent, /Rxd5/);

    // A confirmed move whose journal cleanup fails must not be replayed on
    // every subsequent bounded page, starving later retained receipts.
    await act(async () => root.render(null));
    storage.removeItem("tempo.game-puzzle-play." + dataset);
    globals.indexedDB.clear();
    for (let play = 100; play <= 108; play++) {
      const command = { kind: "move", intent: { dataset, play, step: 0, played: null } };
      const key = ["game-puzzles", dataset, "move", play, 0, "reveal"];
      globals.indexedDB.seed(key, command);
      if (play < 108) globals.indexedDB.failDelete(key);
    }
    requests.splice(0);
    await renderJump(false);
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 60)); });
    const recovered = requests.filter(request => request.path === "/api/tactics/plays/move")
      .map(request => request.body.play);
    assert.deepEqual(recovered, [100, 101, 102, 103, 104, 105, 106, 107, 108],
      "cleanup failures do not prevent later receipt recovery or repeat the first page");
    assert.ok(requests.some(request => request.path === "/api/tactics/game-puzzles/start" &&
      request.body.puzzle === following.puzzle), "a jump proceeds during unrelated receipt recovery");

    await act(async () => root.render(null));
    storage.removeItem("tempo.game-puzzle-play." + dataset);
    globals.indexedDB.clear();
    const retained = { kind: "move", intent: { dataset, play: 999, step: 0, played: "e2e4" } };
    globals.indexedDB.seed(["game-puzzles", dataset, "move", 999, 0, "e2e4"], retained);
    holdUnrelated = true;
    releaseUnrelated = null;
    requests.splice(0);
    await act(async () => root.render(createElement(Notifications, null, createElement(Tactics, {
      sounds, openGame: (...args) => opened.push(args),
    }))));
    await flush();
    await click("From your games");
    const row = document.querySelector(".puzzle-row");
    assert.ok(row && !row.disabled, "a held unrelated move does not disable fresh starts");
    await act(async () => row.click());
    await flush();
    assert.ok(requests.some(request => request.path === "/api/tactics/game-puzzles/start" &&
      request.body.puzzle === found.puzzle), "the selected row starts while unrelated recovery is held");
    await act(async () => { releaseUnrelated(); await new Promise(resolve => setImmediate(resolve)); });

    // A pending Start for an unrelated puzzle cannot gate this exact jump.
    await act(async () => root.render(null));
    storage.removeItem("tempo.game-puzzle-play." + dataset);
    globals.indexedDB.clear();
    const oldEntry = { ...found, puzzle: "game-puzzle:old" };
    const oldStart = { kind: "start", entry: oldEntry, intent: { dataset, puzzle: oldEntry.puzzle,
      revision: oldEntry.revision, practice: true, request: "11111111-1111-1111-1111-111111111111" } };
    globals.indexedDB.seed(["game-puzzles", dataset, "start", oldStart.intent.request], oldStart);
    holdOldStart = true;
    requests.splice(0);
    await renderJump(false);
    await flush();
    assert.ok(requests.some(request => request.path === "/api/tactics/game-puzzles/start" &&
      request.body.puzzle === oldEntry.puzzle), "the unrelated Start is independently retried");
    assert.ok(requests.some(request => request.path === "/api/tactics/game-puzzles/start" &&
      request.body.puzzle === following.puzzle), "a held unrelated Start cannot block the exact jump");
    await act(async () => { releaseOldStart(); await new Promise(resolve => setImmediate(resolve)); });
    assert.ok(globals.indexedDB.entries().some(row => row.command.intent.request === oldStart.intent.request),
      "the uncertain unrelated Start remains saved");
    holdOldStart = false;

    // A matching retained Start must use the same request, even when the
    // background sweep and the explicit jump race each other.
    await act(async () => root.render(null));
    storage.removeItem("tempo.game-puzzle-play." + dataset);
    globals.indexedDB.clear();
    const sameStart = { kind: "start", entry: following, intent: { dataset, puzzle: following.puzzle,
      revision: following.revision, practice: true, request: "22222222-2222-2222-2222-222222222222" } };
    globals.indexedDB.seed(["game-puzzles", dataset, "start", sameStart.intent.request], sameStart);
    holdTargetStart = true;
    requests.splice(0);
    await renderJump(false);
    await flush();
    const starts = requests.filter(request => request.path === "/api/tactics/game-puzzles/start" &&
      request.body.puzzle === following.puzzle);
    assert.equal(starts.length, 1, "same-target recovery and jump share one physical delivery");
    assert.equal(starts[0].body.request, sameStart.intent.request, "same-target retry preserves the exact request");
    await act(async () => { releaseTargetStart(); await new Promise(resolve => setImmediate(resolve)); });
    holdTargetStart = false;

    // Different saved request identities for the same target are both durable
    // commands. A failed cleanup of the first must not replay it in place of
    // the second when the bounded Start sweep advances.
    await act(async () => root.render(null));
    storage.removeItem("tempo.game-puzzle-play." + dataset);
    globals.indexedDB.clear();
    const duplicate = { ...sameStart, intent: { ...sameStart.intent,
      request: "33333333-3333-3333-3333-333333333333" } };
    const firstKey = ["game-puzzles", dataset, "start", sameStart.intent.request];
    globals.indexedDB.seed(firstKey, sameStart);
    globals.indexedDB.seed(["game-puzzles", dataset, "start", duplicate.intent.request], duplicate);
    globals.indexedDB.failDelete(firstKey);
    requests.splice(0);
    await act(async () => root.render(createElement(Notifications, null, createElement(Tactics, {
      sounds, openGame: (...args) => opened.push(args),
    }))));
    await flush();
    await click("From your games");
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 30)); });
    assert.deepEqual(requests.filter(request => request.path === "/api/tactics/game-puzzles/start" &&
      request.body.puzzle === following.puzzle).map(request => request.body.request),
      [sameStart.intent.request, duplicate.intent.request], "each retained Start identity is settled exactly once");

    // Settling one jump must never erase or replace a later addressed jump.
    await act(async () => root.render(null));
    storage.removeItem("tempo.game-puzzle-play." + dataset);
    globals.indexedDB.clear();
    let changeJump;
    const nextJump = { ...found, dataset };
    function Host() {
      const [currentJump, setCurrentJump] = useState(jump);
      changeJump = setCurrentJump;
      return createElement(Notifications, null, createElement(Tactics, {
        sounds, openGame: (...args) => opened.push(args), gamePuzzleJump: currentJump,
        onGamePuzzleJump: setCurrentJump,
      }));
    }
    holdTargetStart = true;
    requests.splice(0);
    await act(async () => root.render(createElement(Host)));
    await flush();
    assert.ok(requests.some(request => request.path === "/api/tactics/game-puzzles/start" &&
      request.body.puzzle === following.puzzle));
    await act(async () => changeJump(nextJump));
    await act(async () => { releaseTargetStart(); await new Promise(resolve => setImmediate(resolve)); });
    holdTargetStart = false;
    await flush();
    assert.ok(requests.some(request => request.path === "/api/tactics/game-puzzles/start" &&
      request.body.puzzle === found.puzzle), "an older Start receipt cannot clear the newer jump");
  } finally {
    await act(async () => { root.unmount(); });
    for (const name of Object.keys(globals)) {
      if (previous[name]) Object.defineProperty(globalThis, name, previous[name]);
      else delete globalThis[name];
    }
  }
});
