import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement, useState } from "react";
import { createRoot } from "react-dom/client";
import { Chess } from "chess.js";
import { installBoardGeometry, playBoardMove } from "./board-fixture.js";

function puzzleJournal() {
  const entries = new Map();
  const failedDeletes = new Set();
  function compare(left, right) {
    for (let i = 0; i < Math.min(left.length, right.length); i++) {
      if (left[i] === right[i]) continue;
      if (Array.isArray(left[i])) return 1;
      if (Array.isArray(right[i])) return -1;
      return left[i] < right[i] ? -1 : 1;
    }
    return left.length - right.length;
  }
  const IDBKeyRange = { bound: (first, last, openFirst, openLast) => ({ first, last, openFirst, openLast }) };
  const indexedDB = {
    cmp: compare,
    open() {
      const request = { result: {
        close() {},
        transaction() {
          const tx = { objectStore() { return store; } };
          let pending = 0;
          function call(run) {
            const request = {};
            pending++;
            queueMicrotask(() => {
              request.result = run();
              request.onsuccess?.();
              if (--pending === 0) tx.oncomplete?.();
            });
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
            add: (command, key) => call(() => entries.set(JSON.stringify(key), { command, key })),
            put: (command, key) => call(() => entries.set(JSON.stringify(key), { command, key })),
            delete: key => {
              if (failedDeletes.has(JSON.stringify(key))) {
                const request = {};
                queueMicrotask(() => tx.onabort?.());
                return request;
              }
              return call(() => entries.delete(JSON.stringify(key)));
            },
          };
          return tx;
        },
      } };
      queueMicrotask(() => request.onsuccess());
      return request;
    },
  };
  indexedDB.seed = (key, command) => entries.set(JSON.stringify(key), { key, command });
  indexedDB.failDelete = key => failedDeletes.add(JSON.stringify(key));
  indexedDB.clear = () => { entries.clear(); failedDeletes.clear(); };
  return { indexedDB, IDBKeyRange };
}

test("mounted Tactics keeps schedule and blind game practice independent and recovers exact commands", t => mountedTactics(t));
test("Practice reauthorizes a late Reveal across a peer change", t => mountedTactics(t, "reveal"));
test("Practice reauthorizes a late Start across hide and return", t => mountedTactics(t, "start"));
test("Game Puzzle Start keeps its exact physical slot after timeout", t => mountedTactics(t, "timeout"));

test("Practice reauthorizes a late Correction across a peer change", t => mountedTactics(t, "correction"));
test("Game Puzzle recovery keeps its Move slot across remount", t => mountedTactics(t, "recovery"));

async function mountedTactics(t, race) {
  const { outputFiles: [bundle] } = await build({
    stdin: {
      contents: `export { readWorkspaceView } from "./src/api.js"; export { Tactics } from "./src/library.jsx";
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
    window, document, HTMLElement: window.HTMLElement, getComputedStyle: window.getComputedStyle,
    ResizeObserver: class { observe() {} disconnect() {} }, sessionStorage: storage, localStorage: storage, ...puzzleJournal(),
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
    const firstPuzzle = { puzzle: "game-puzzle:one", revision: "first", game: "game-1", ply: 7,
      motif: "Mate in 1", first_piece: "queen", played_day: "2022-01-01" };
    const following = { ...firstPuzzle, puzzle: "game-puzzle:two", game: "game-2", motif: "Hanging piece", first_piece: "rook", ply: 11 };
    const board = new Chess("7k/5Q2/6K1/8/8/8/8/8 w - - 0 1");
    const gameView = { dataset, mode: "practice", play: 73, puzzle: firstPuzzle.puzzle, color: "white",
      fen: board.fen(), legal: board.moves({ verbose: true }).map(move => move.lan),
      step: 0, result: null, solution: null, last_move: null };
    const mate = new Chess(gameView.fen);
    mate.move("f7g7");
    const solved = { ...gameView, fen: mate.fen(), step: 1, legal: [], result: { rating: "Good" },
      solution: { fen: gameView.fen, moves: ["f7g7"] }, last_move: "f7g7", before_fen: gameView.fen };
    let restoreSolved = false;
    let restoreCorrected = false;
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
    let holdSavedStart = null;
    let releaseSavedStart;
    let restoreFailures = 0, startReceipt = null;
    let pendingGameCorrection = false;
    let loseGameCorrectionReply = false;
    let holdTargetStart = false;
    let releaseTargetStart;
    let holdFirstStart = false;
    let releaseFirstStart;
    const requests = [];
    const opened = [];
    const opportunities = [];
    const reportDate = "2026-12-29";
    const trendsURL = "/api/games/tactical-trends?dataset=" + dataset + "&range=90";
    const impactURL = "/api/games/tactical-impact?dataset=" + dataset + "&revision=1&end=" + reportDate;
    const randomPath = "/api/tactics/game-puzzles/random?dataset=" + dataset;
    const weights = [["Mate", 4], ["Hanging piece", 1]];
    let randomEntry = null;
    const draws = () => requests.filter(request => request.path.startsWith(randomPath));
    let candidates = [];
    let stalePuzzle = false, withheld = false, demoBlocked = false;
    let failMotifList = false;
    let heldPlay, delayedStart, delayedReveal, delayedCorrection;
    let holdCursor = false;
    let loseCursorStart = false;
    let releaseCursor;
    t.mock.method(globalThis, "fetch", async (path, options) => {
      const method = options?.method ?? "GET";
      const body = options?.body ? JSON.parse(options.body) : undefined;
      requests.push(body ? { method, path, body } : { method, path });
      if (path.startsWith(randomPath)) {
        return Response.json({ dataset, weights, entry: randomEntry && { dataset, ...randomEntry } });
      }
      if (path.startsWith("/api/games/tactical-opportunities?")) {
        return Response.json({ dataset, revision: 1, next: null, items: [
          {game: firstPuzzle.game, day: reportDate, white: "White", black: "Black", ply: firstPuzzle.ply,
            played: "f7f6", solution: "f7g7", motif: "Mate", outcome: "missed"},
        ] });
      }
      if (path.startsWith("/api/tactics/game-puzzles?")) {
        const params = new URLSearchParams(path.split("?")[1]);
        assert.ok(!params.has("filter"));
        if (params.has("after") && params.get("piece") === "rook") {
          return Response.json({ code: "stale_puzzle_cursor" }, { status: 409 });
        }
        const motifs = ["Hanging piece", "Mate in 1", "Skewer"];
        const rows = [firstPuzzle, following].filter(entry =>
          (!params.has("motif") || entry.motif === params.get("motif")) &&
          (!params.has("piece") || entry.first_piece === params.get("piece")) &&
          (!params.has("from") || entry.played_day >= params.get("from")) &&
          (!params.has("through") || entry.played_day <= params.get("through")));
        const next = params.get("motif") === "Hanging piece" && !params.has("after") ? "older" : null;
        if (params.get("motif") === "Mate in 1") {
          if (failMotifList) return Response.json({ code: "view_unavailable", error: "List unavailable" }, { status: 503 });
          if (params.has("after") && holdCursor) await new Promise(resolve => { releaseCursor = resolve; });
          return Response.json(params.has("after")
            ? { dataset, rows: [{ ...firstPuzzle, game: "another-game" }], motifs, next: null }
            : { dataset, rows, motifs, next: "older-mate" });
        }
        return Response.json({ dataset, rows, motifs, next });
      }
      switch (path) {
        case trendsURL:
          return Response.json({ dataset, revision: 1, today: reportDate, earliest: reportDate,
            start: "2026-10-01", end: reportDate, pending: 0, undated: 0,
            coverage: [{ day: reportDate, games: 2, complete: 2 }],
            days: [{ day: reportDate, motif: "Mate", found: 0, missed: 2, equivalent: 0 }] });
        case impactURL:
          return Response.json({ dataset, revision: 1, start: "2026-11-30", end: reportDate, games: 2, complete: 2,
            rows: ["", "Mate"].map(motif => ({ motif, missed: 2, found: 0, equivalent: 0, scored: 2, major: 2,
              wins: 1, draws: 0, losses: 1, unknown: 0, average_swing: 60 })), candidates });
        case "/api/context":
          return Response.json({ dataset });
        case "/api/tactics/packs":
          return Response.json({ dataset, revision: null, themes: [] });
        case "/api/tactics":
          return Response.json([{ id: "personal-tactic", name: "Saved personal puzzle" }]);
        case "/api/tactics/game-puzzles/start":
          if (delayedStart) return { ok:true, json: () => delayedStart.promise };
          assert.equal(body.practice, true);
          if (startReceipt) return Response.json({dataset, play:73, request:body.request, accepted:true, code:startReceipt});
          if (stalePuzzle) return Response.json({ code: "puzzle_changed" }, { status: 409 });
          if (loseCursorStart) {
            loseCursorStart = false;
            return Response.json({ error: "Lost page Start" }, { status: 503 });
          }
          if (body.request === holdSavedStart) {
            return new Promise(resolve => { releaseSavedStart = () => resolve(Response.json(
              body.puzzle === following.puzzle ? exchangeView : gameView)); });
          }
          if (body.puzzle === following.puzzle) {
            if (holdTargetStart) return new Promise(resolve => { releaseTargetStart = () => resolve(Response.json(exchangeView)); });
            if (lostNext) {
              lostNext = false;
              return Response.json({ error: "Lost next start" }, { status: 503 });
            }
            return Response.json(alternativeFinish ? alternativeView : exchangeView);
          }
          assert.equal(body.puzzle, firstPuzzle.puzzle);
          if (holdFirstStart) return new Promise(resolve => { releaseFirstStart = () => resolve(Response.json(gameView)); });
          return Response.json(gameView);
        case "/api/tactics/demonstrations/74?dataset=" + dataset:
          if (demoBlocked) return Response.json({code:"opening_answer_withheld"}, {status:409});
          return Response.json(alternativeFinish ? { gain: 3, moves: ["e4d5", "f6d5", "d1d5"] }
            : { gain: 4, moves: ["d1d5", "e6d5"] });
        case "/api/tactics/plays/74":
          if (withheld) return Response.json({code:"opening_answer_withheld"}, {status:409});
          return Response.json({ ...exchangeView, legal: [], result: { rating: "Again" },
            solution: { fen: exchangeBoard.fen(), moves: ["d1d5"] }, payoff: true });
        case "/api/tactics/plays/73":
          if (heldPlay) return { ok: true, json: () => heldPlay.promise };
          if (withheld) return Response.json({code:"opening_answer_withheld", error:"Finish Study"}, {status:409});
          if (restoreSolved) return Response.json(solved);
          if (restoreCorrected) return Response.json({ ...gameView, legal: [], result: { rating: "Again" },
            solution: solved.solution, correction: { step: 1, fen: solved.fen, guide: null, last_move: "f7g7" } });
          if (restoreFailures > 0) {
            restoreFailures--;
            return Response.json({ error: "Saved play temporarily unavailable", code: "view_unavailable" }, { status: 503 });
          }
          return Response.json(pendingGameCorrection ? { ...gameView, legal: [], result: { rating: "Again" },
            solution: { fen: gameView.fen, moves: ["f7g7"] },
            correction: { step: 0, fen: gameView.fen, guide: "f7g7", last_move: null } } : gameView);
        case "/api/tactics/plays/correction":
          if (delayedCorrection) return {ok:true, json: () => delayedCorrection.promise};
          pendingGameCorrection = false;
          return Response.json({ step: 1, guide: null, last_move: "f7g7", fen: solved.fen,
            playback: { before: gameView.fen, moves: ["f7g7"] } });
        case "/api/tactics/plays/move":
          if (body.play === 73 && body.played === "f7g7") return Response.json(solved);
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
          if (body.play === 74 && delayedReveal) return {ok:true, json: () => delayedReveal.promise};
          if (body.play === 74 && withheld) return Response.json({dataset, play:74, step:body.step,
            accepted:true, code:"opening_answer_withheld"});
          if (body.play === 74) return Response.json({ ...exchangeView, legal: [], result: { rating: "Again" },
            solution: { fen: exchangeBoard.fen(), moves: ["d1d5"] }, before_fen: exchangeBoard.fen(), payoff: true });
          if (loseGameCorrectionReply) {
            loseGameCorrectionReply = false;
            pendingGameCorrection = true;
            return Response.json({ error: "Lost accepted correction result" }, { status: 503 });
          }
          if (pendingGameCorrection) return Response.json({ ...gameView, legal: [], result: { rating: "Again" },
            solution: { fen: gameView.fen, moves: ["f7g7"] }, before_fen: gameView.fen,
            correction: { step: 0, fen: gameView.fen, guide: "f7g7", last_move: null } });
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
    const selected = () => document.querySelector('nav[aria-label="Tactics"] [aria-pressed=true]')?.textContent;
    assert.equal(selected(), "Dashboard");
    assert.deepEqual(requests.splice(0), reads("/api/context", trendsURL, impactURL),
      "landing on the dashboard must not open packs, start exercises or contact other sources");
    await click("Packs");
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 30)); });
    assert.doesNotMatch(document.body.textContent, /Unsupported puzzle recovery input/, "Pack recovery uses only its addressed journal contract");
    assert.deepEqual(requests.splice(0), reads("/api/tactics/packs", "/api/context"));

    assert.equal(selected(), "Packs");
    await click("Puzzle library");
    assert.equal(selected(), "Puzzle library");
    assert.deepEqual(requests.splice(0), reads("/api/tactics"));
    assert.ok(button("Saved personal puzzle"));

    await click("Captured");
    assert.deepEqual(requests.splice(0), [...reads("/api/study", "/api/context"), next("captured")]);
    assert.match(document.body.textContent, /No puzzles in this group are ready for review or learning right now/);

    await click("From your games");
    assert.deepEqual(requests.splice(0).map(request => request.path).sort(), [
      "/api/context", "/api/tactics/game-puzzles?dataset=" + dataset,
      "/api/tactics/game-puzzles/archive?dataset=" + dataset,
    ].sort());
    assert.doesNotMatch(document.body.textContent, /Hanging piece|Mate in 1/);
    assert.equal(document.querySelectorAll(".puzzle-row").length, 2);
    assert.match(document.body.textContent, /Only the first missed mate from each game is included/);
    for (const retired of ["All", "Found", "Missed"]) assert.equal(button(retired), undefined);
    assert.doesNotMatch(document.querySelector(".game-puzzle-list").textContent, /Found|Missed/);
    await click("Choose a motif to drill");
    assert.ok([...document.querySelector(themeSelect).options].some(option => option.value === "Skewer"));
    await chooseTheme("Hanging piece");
    assert.equal(document.querySelectorAll(".puzzle-row").length, 1);
    assert.match(document.querySelector(".puzzle-row").textContent, /Hanging piece · RookMove 6/);
    await click("Next page");
    assert.match(requests.at(-1).path, /motif=Hanging\+piece&after=older$/);
    assert.match(document.body.textContent, /Page 2/);
    await change("label:nth-of-type(2) select", "rook");
    assert.match(requests.at(-1).path, /motif=Hanging\+piece&piece=rook$/);
    await click("Next page");
    assert.match(document.body.textContent, /Page 1/, "a stale cursor reloads the first page with current filters");
    assert.match(document.querySelector(".puzzle-row").textContent, /Hanging piece · RookMove 6/);
    await change("label:nth-of-type(2) select", "queen");
    assert.match(document.body.textContent, /No playable game puzzles match/);
    await click("Hide themes and pieces");
    assert.doesNotMatch(document.body.textContent, /Hanging piece|Mate in 1/);
    assert.equal(document.querySelectorAll(".puzzle-row").length, 2);
    await click("Choose a motif to drill");
    assert.deepEqual(requests.splice(0), reads(
      "/api/tactics/game-puzzles?dataset=" + dataset + "&motif=Hanging+piece",
      "/api/tactics/game-puzzles?dataset=" + dataset + "&motif=Hanging+piece&after=older",
      "/api/tactics/game-puzzles?dataset=" + dataset + "&motif=Hanging+piece&piece=rook",
      "/api/tactics/game-puzzles?dataset=" + dataset + "&motif=Hanging+piece&piece=rook&after=older",
      "/api/tactics/game-puzzles?dataset=" + dataset + "&motif=Hanging+piece&piece=rook",
      "/api/tactics/game-puzzles?dataset=" + dataset + "&motif=Hanging+piece&piece=queen",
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
    assert.doesNotMatch(document.body.textContent, /Hanging piece|Mate in 1/);
    async function peerChanged() {
      const peer = new BroadcastChannel("tempo-opening-disclosure");
      const observed = new BroadcastChannel("tempo-opening-disclosure");
      try {
        await act(async () => new Promise(resolve => {
          observed.onmessage = resolve;
          peer.postMessage(null);
        }));
      } finally { peer.close(); observed.close(); }
    }
    if (race === "correction") {
      t.mock.timers.enable({ apis: ["setTimeout"] });
      pendingGameCorrection = true;
      await click("Game puzzleMove 42022-01-01Practice →");
      await click("Reveal answer");
      await tick(3000);
      assert.match(document.body.textContent, /Correct the move: Qg7/);
      delayedCorrection = Promise.withResolvers();
      await act(async () => playBoardMove(window, document.querySelector('[aria-label="Interactive chessboard"]'), "f7g7"));
      await tick(10);
      const corrections = () => requests.filter(request => request.path.endsWith("/plays/correction"));
      assert.equal(corrections().length, 1);
      withheld = true;
      await peerChanged();
      await flush();
      await act(async () => delayedCorrection.resolve({ step:1, guide:null, last_move:"f7g7", fen:solved.fen,
        playback:{before:gameView.fen,moves:["f7g7"]} }));
      await tick(2000);
      assert.equal(document.querySelector('[aria-label="Interactive chessboard"]'), null);
      assert.match(document.body.textContent, /Finish the active Study/);
      withheld = false;
      restoreCorrected = true;
      await peerChanged();
      await tick(2000);
      assert.ok(button("View source game"));
      assert.equal(corrections().length, 1);
      return;
    }
    if (race === "timeout" || race === "start") {
      const starts = () => requests.filter(request => request.path.endsWith("/game-puzzles/start"));
      delayedStart = Promise.withResolvers();
      t.mock.timers.enable({ apis: ["setTimeout"] });
      await click("Game puzzleMove 42022-01-01Practice →");
      assert.equal(starts().length, 1);
      if (race === "timeout") {
        await act(async () => t.mock.timers.tick(5001));
        await click("Retry");
        const outstanding = starts().length;
        await act(async () => delayedStart.resolve(gameView));
        assert.equal(outstanding, 1, "one unresolved physical Start per request");
        assert.equal(button("Reveal answer"), undefined, "late delivery cannot select a board");
        delayedStart = null;
        await click("Retry");
        assert.deepEqual(starts().map(entry => entry.body.request), Array(2).fill(starts()[0].body.request));
        assert.ok(button("Reveal answer"));
      } else {
        withheld = true;
        await visibility(true);
        await visibility(false);
        await act(async () => delayedStart.resolve(solved));
        await flush();
        assert.doesNotMatch(document.body.textContent, /Qg7/);
        assert.match(document.body.textContent, /Finish the active Study/);
        restoreSolved = true;
        withheld = false;
        await visibility(false);
        await flush();
        assert.match(document.body.textContent, /Qg7/);
        assert.equal(starts().length, 1);
      }
      return;
    }
    await click("Game puzzleMove 42022-01-01Practice →");
    assert.doesNotMatch(document.body.textContent, /Hanging piece|Mate in 1/);
    assert.ok(button("Reveal answer"));
    assert.equal(button("View source game"), undefined);
    assert.ok(!("misses_only" in requests.at(-1).body));
    assert.ok(!requests.some(request => request.path === "/api/tactics/plays"), "The pack entry point is independent");
    await click("Reveal answer");
    await click("Back to game puzzles");
    const moves = requests.filter(request => request.path === "/api/tactics/plays/move");
    assert.equal(moves.length, 2, "Returning to the collection recovers a move even after its play pointer is gone");
    assert.deepEqual(moves[0], moves[1]);
    await click("Choose a motif to drill");
    await chooseTheme("Mate in 1");
    await click("Drill Mate in 1");
    assert.ok(!("misses_only" in requests.at(-1).body));
    assert.equal(requests.at(-1).body.puzzle, firstPuzzle.puzzle);
    await act(async () => root.render(null));
    await act(async () => root.render(createElement(Notifications, null, createElement(Tactics, {
      sounds, openGame: (...args) => opened.push(args),
    }))));
    await flush();
    await click("From your games");
    assert.match(document.body.textContent, /Motif drill/);
    await click("Reveal answer");
    assert.ok(button("View source game"));
    assert.doesNotMatch(document.body.textContent, /Found in game|Missed in game/);
    assert.match(document.body.textContent, /Again · Queued for Study review/);
    await click("Next puzzle");
    assert.match(requests.at(-2).path, /motif=Mate\+in\+1&after=older-mate$/);
    assert.ok(!("misses_only" in requests.at(-1).body));
    await click("Reveal answer");
    assert.equal(button("Next puzzle"), undefined);
    await click("Back to game puzzles");
    await chooseTheme("");
    assert.ok(!requests.some(request => request.path.startsWith("/api/study/next")), "Tactics does not open or advance the Study session");
    assert.deepEqual(opened, []);

    await click("Mate in 1 · QueenMove 42022-01-01Practice →");
    await click("Reveal answer");
    assert.ok(button("View source game"));
    assert.match(document.body.textContent, /Again · Queued for Study review/);
    await click("Next puzzle");
    assert.ok(button("Retry"));
    assert.ok(!button("Next puzzle"), "an unresolved Start leaves only the exact Retry action");
    await click("Retry");
    const successors = requests.filter(request => request.path === "/api/tactics/game-puzzles/start" &&
      request.body.puzzle === following.puzzle);
    assert.equal(successors.length, 2);
    assert.deepEqual(successors[0], successors[1]);
    assert.equal(button("View source game"), undefined, "The next puzzle remains blind");

    // Depart a held foreground Start, then choose a fresh row. Its physical
    // request remains in flight without owning the collection or new board.
    await click("Back to game puzzles");
    await click("Mate in 1 · QueenMove 42022-01-01Practice →");
    await click("Reveal answer");
    holdTargetStart = true;
    requests.splice(0);
    await click("Next puzzle");
    const departed = requests.find(request => request.path === "/api/tactics/game-puzzles/start");
    assert.equal(departed.body.puzzle, following.puzzle);
    await click("Back to game puzzles");
    await flush();
    const freshRow = document.querySelector(".puzzle-row");
    assert.ok(freshRow && !freshRow.disabled, "departed foreground Start cannot block a fresh row");
    holdFirstStart = true;
    await act(async () => freshRow.click());
    await flush();
    const freshStart = requests.filter(request => request.path === "/api/tactics/game-puzzles/start").at(-1);
    assert.equal(freshStart.body.puzzle, firstPuzzle.puzzle);
    assert.ok(!document.querySelector(".puzzle-row") || document.querySelector(".puzzle-row").disabled,
      "two outstanding foreground deliveries exhaust the physical admission bound");
    holdTargetStart = false;
    await act(async () => { releaseTargetStart(); await new Promise(resolve => setImmediate(resolve)); });
    assert.match(document.body.textContent, /Opening puzzle/, "old settlement cannot clear the newer pending selection");
    assert.equal(requests.filter(request => request.path === "/api/tactics/game-puzzles/start" &&
      request.body.request === departed.body.request).length, 1, "recovery never duplicates a live departed Start delivery");
    holdFirstStart = false;
    await act(async () => { releaseFirstStart(); await new Promise(resolve => setImmediate(resolve)); });
    assert.ok(button("Reveal answer"));
    assert.equal(JSON.parse(storage.getItem("tempo.game-puzzle-play." + dataset)).entry.puzzle, firstPuzzle.puzzle,
      "the later selected board survives old completion");

    await click("Reveal answer");
    holdTargetStart = true;
    await click("Next puzzle");
    await click("Back to game puzzles");
    await flush();
    holdTargetStart = false;
    await act(async () => { releaseTargetStart(); await new Promise(resolve => setImmediate(resolve)); });
    const afterDeparture = document.querySelector(".puzzle-row");
    assert.ok(afterDeparture && !afterDeparture.disabled,
      "late departure settlement leaves the collection rows enabled without another render trigger");
    await act(async () => afterDeparture.click());
    await flush();
    assert.ok(button("Reveal answer"));


    await act(async () => root.render(null));
    storage.setItem("tempo.game-puzzle-play." + dataset, JSON.stringify({ play: 73, entry: firstPuzzle }));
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
    if (race === "recovery") {
      const moves = () => requests.filter(request => request.path.endsWith("/plays/move") && request.body.play === 999);
      await act(async () => root.render(null));
      await renderJump(false);
      await flush();
      const count = moves().length;
      await act(async () => { releaseUnrelated(); await new Promise(resolve => setImmediate(resolve)); });
      assert.equal(count, 1, "one physical saved Move after remount");
      assert.ok(button("Reveal answer"), "a parked sweep leaves the selected play available");
      return;
    }
    await act(async () => { releaseUnrelated(); await new Promise(resolve => setImmediate(resolve)); });
    holdUnrelated = false;
    assert.ok(!requests.some(request => request.path === "/api/tactics/plays/73"));
    if (race === "reveal") {
      delayedReveal = Promise.withResolvers();
      await click("Reveal answer");
      withheld = true;
      await peerChanged();
      await act(async () => delayedReveal.resolve({ ...exchangeView, legal: [], result: { rating: "Again" },
        solution: { fen: exchangeBoard.fen(), moves: ["d1d5"] }, before_fen: exchangeBoard.fen(), payoff: true }));
      await flush();
      assert.doesNotMatch(document.body.textContent, /Rxd5/);
      assert.match(document.body.textContent, /Finish the active Study/);
      assert.ok(requests.some(request => request.path.endsWith("/plays/74")));
      assert.ok(!requests.some(request => request.path.includes("/move-glyphs/puzzle/74")));
      withheld = false;
      await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
      await flush();
      assert.match(document.body.textContent, /Rxd5/);
      assert.equal(requests.filter(request => request.path.endsWith("/plays/move") && request.body.play === 74).length, 1);
      return;
    }
    withheld = true;
    await click("Reveal answer");
    await flush();
    assert.match(document.body.textContent, /Finish the active Study/);
    assert.doesNotMatch(document.body.textContent, /Rxd5/);
    withheld = false;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    await flush();
    assert.equal(requests.filter(request => request.path.endsWith("/plays/move") && request.body.play === 74).length, 1);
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
      assert.match(document.querySelector('[aria-label="Solution review"]').textContent, /exd5/);
      await renderJump(true);
      assert.doesNotMatch(document.body.textContent, /Winning exchange/);
      assert.equal(requests.filter(request => request.path.includes("/demonstrations/")).length, 1);
      await renderJump(false);
      for (demoBlocked of [true, false]) {
        await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
        await flush();
        assert.equal(document.body.textContent.includes("Winning exchange"), !demoBlocked);
        assert.ok(document.body.textContent.includes("Rxd5"));
      }
      const moves = () => requests.filter(request => request.path.endsWith("/plays/move")).length;
      const sent = moves();
      for (withheld of [true, false]) {
        await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
        await flush();
        assert.equal(document.body.textContent.includes("Winning exchange"), !withheld);
        assert.equal(document.body.textContent.includes("Rxd5"), !withheld);
        assert.equal(moves(), sent);
      }
    } finally {
      delete document.hidden;
    }

    await act(async () => root.render(null));
    storage.removeItem("tempo.game-puzzle-play." + dataset);
    requests.splice(0);
    alternativeFinish = true;
    await renderJump(false);
    await flush();
    await click("Review solution");
    await flush();
    assert.equal(requests.filter(request => request.path.includes("/demonstrations/")).length, 1);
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
      request.body.puzzle === firstPuzzle.puzzle), "the selected row starts while unrelated recovery is held");
    await act(async () => { releaseUnrelated(); await new Promise(resolve => setImmediate(resolve)); });

    await click("Back to game puzzles");
    requests.splice(0);
    startReceipt = "opening_answer_withheld";
    withheld = true;
    await act(async () => document.querySelector(".puzzle-row").click());
    await flush();
    assert.ok(button("Retry saved play"), "accepted Start with a hidden view retries only the play");
    assert.equal(JSON.parse(storage.getItem("tempo.game-puzzle-play." + dataset)).play, 73);
    assert.equal(button("Reveal answer"), undefined);
    await act(async () => root.render(null));
    withheld = false;
    startReceipt = null;
    await act(async () => root.render(createElement(Notifications, null, createElement(Tactics, { sounds }))));
    await flush();
    await click("From your games");
    assert.ok(button("Reveal answer"));
    assert.equal(requests.filter(r => r.path === "/api/tactics/game-puzzles/start").length, 1);
    assert.equal(requests.filter(r => r.path === "/api/tactics/plays/73").length, 2);

    // An accepted play pointer uses a distinct addressed restore and retry.
    await act(async () => root.render(null));
    globals.indexedDB.clear();
    // Another mounted view has cancelled this play, but its decoder is still running.
    heldPlay = Promise.withResolvers();
    const oldPlay = new AbortController();
    const cancelledPlay = module.exports.readWorkspaceView("tactics/plays/73", oldPlay.signal, { key: "tactics/plays" });
    await flush();
    oldPlay.abort();
    await assert.rejects(cancelledPlay, { name: "AbortError" });
    restoreFailures = 2;
    storage.setItem("tempo.game-puzzle-play." + dataset, JSON.stringify({ play: 73, entry: firstPuzzle }));
    requests.splice(0);
    await act(async () => root.render(createElement(Notifications, null, createElement(Tactics, {
      sounds, openGame: (...args) => opened.push(args),
    }))));
    await flush();
    await click("From your games");
    assert.equal(requests.filter(request => request.path === "/api/tactics/plays/73").length, 0,
      "a game restore must wait for the previous play decoder");
    await act(async () => { heldPlay.resolve(gameView); heldPlay = null; });
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 400)); });
    assert.ok(button("Retry saved play"), "a failed restore exposes its exact retry independently");
    await click("Retry saved play");
    assert.ok(button("Reveal answer"));
    assert.equal(requests.filter(request => request.path === "/api/tactics/plays/73").length, 3);
    assert.equal(requests.filter(request => request.path === "/api/tactics/game-puzzles/start").length, 0,
      "restoring an accepted play never creates a new Start");

    // Start was accepted but the tab closed before saving its play pointer.
    for (startReceipt of [null, "view_unavailable"]) {
      await act(async () => root.render(null));
      storage.removeItem("tempo.game-puzzle-play." + dataset);
      globals.indexedDB.clear();
      const drill = new URLSearchParams({ dataset, motif: "Mate in 1", piece: "queen",
        from: "2021-12-01", through: "2022-02-01" }).toString();
      const intent = { dataset, puzzle: firstPuzzle.puzzle, revision: firstPuzzle.revision,
        practice: true, misses_only: true, request: crypto.randomUUID() };
      globals.indexedDB.seed(["game-puzzles", dataset, "start", intent.request],
        { kind: "start", entry: { ...firstPuzzle, drill }, intent });
      requests.splice(0);
      await act(async () => root.render(createElement(Notifications, null, createElement(Tactics, {
        sounds, openGame: (...args) => opened.push(args),
      }))));
      await flush();
      await click("From your games");
      assert.deepEqual(requests.filter(r => r.path.endsWith("/start")).map(r => r.body), [intent]);
      assert.equal(requests.filter(r => r.path === "/api/tactics/plays/73").length, startReceipt ? 1 : 0);
      startReceipt = null;
      await click("Reveal answer");
      assert.ok(button("Next puzzle"), "journal recovery restores the filtered drill page");
      await click("Next puzzle");
      assert.equal(requests.at(-2).path, "/api/tactics/game-puzzles?" + drill + "&after=older-mate");
      assert.ok(!("misses_only" in requests.at(-1).body));
    }

    // Start IDs from the v1 journal remain immutable and recover independently.
    // A held, unrelated pending Start cannot block a selected exact target or
    // replace its view after settlement.
    await act(async () => root.render(null));
    storage.removeItem("tempo.game-puzzle-play." + dataset);
    globals.indexedDB.clear();
    holdSavedStart = "00000000-0000-0000-0000-000000000001";
    const olderStart = { kind: "start", entry: { ...firstPuzzle, found: true }, intent: {
      dataset, puzzle: firstPuzzle.puzzle, revision: firstPuzzle.revision, practice: true, request: holdSavedStart,
    } };
    globals.indexedDB.seed(["game-puzzles", dataset, "start", holdSavedStart], olderStart);
    requests.splice(0);
    await renderJump(false);
    await flush();
    const starts = () => requests.filter(request => request.path === "/api/tactics/game-puzzles/start");
    assert.ok(starts().some(request => JSON.stringify(request.body) === JSON.stringify(olderStart.intent)),
      "the v1 Start is recovered using the original request");
    assert.ok(starts().some(request => request.body.puzzle === following.puzzle),
      "a held unrelated Start cannot gate a new selection");
    await act(async () => { releaseSavedStart(); await new Promise(resolve => setImmediate(resolve)); });
    assert.equal(JSON.parse(storage.getItem("tempo.game-puzzle-play." + dataset)).entry.puzzle, following.puzzle,
      "the late unrelated Start cannot replace the selection");
    holdSavedStart = null;

    // A legacy scalar for the same puzzle is also a distinct request: import
    // and settle it by its original ID while a fresh selection starts.
    await act(async () => root.render(null));
    storage.removeItem("tempo.game-puzzle-play." + dataset);
    globals.indexedDB.clear();
    holdSavedStart = "00000000-0000-0000-0000-000000000002";
    const scalarStart = { ...olderStart, entry: following, intent: {
      ...olderStart.intent, puzzle: following.puzzle, revision: following.revision, request: holdSavedStart,
    } };
    storage.setItem("tempo.lichess.v1.game-puzzles", JSON.stringify(scalarStart));
    requests.splice(0);
    await renderJump(false);
    await flush();
    assert.ok(starts().some(request => request.body.request === holdSavedStart),
      "the v1 scalar Start is imported and retried exactly");
    assert.ok(starts().some(request => request.body.puzzle === following.puzzle &&
      request.body.request !== holdSavedStart), "a same-target legacy Start cannot consume a new selection");
    await act(async () => { releaseSavedStart(); await new Promise(resolve => setImmediate(resolve)); });
    assert.equal(storage.getItem("tempo.lichess.v1.game-puzzles"), null);
    holdSavedStart = null;

    await act(async () => root.render(null));
    storage.removeItem("tempo.game-puzzle-play." + dataset);
    globals.indexedDB.clear();
    for (let index = 1; index <= 9; index++) {
      const request = "00000000-0000-0000-0000-" + String(index).padStart(12, "0");
      const command = { ...olderStart, intent: { ...olderStart.intent, request } };
      const key = ["game-puzzles", dataset, "start", request];
      globals.indexedDB.seed(key, command);
      if (index < 9) globals.indexedDB.failDelete(key);
    }
    requests.splice(0);
    await renderJump(false);
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 60)); });
    assert.deepEqual(starts().filter(request => request.body.puzzle === firstPuzzle.puzzle).map(request => request.body.request),
      Array.from({ length: 9 }, (_, index) => "00000000-0000-0000-0000-" + String(index + 1).padStart(12, "0")),
      "failed Start cleanup retains the cursor and does not starve later requests");

    // Settling one jump must never erase or replace a later addressed jump.
    await act(async () => root.render(null));
    storage.removeItem("tempo.game-puzzle-play." + dataset);
    globals.indexedDB.clear();
    let changeJump;
    const nextJump = { ...firstPuzzle, dataset };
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
    await flush();
    assert.ok(requests.some(request => request.path === "/api/tactics/game-puzzles/start" &&
      request.body.puzzle === firstPuzzle.puzzle), "superseding jump proceeds while the earlier foreground delivery is held");
    await act(async () => { releaseTargetStart(); await new Promise(resolve => setImmediate(resolve)); });
    holdTargetStart = false;
    await flush();
    assert.ok(requests.some(request => request.path === "/api/tactics/game-puzzles/start" &&
      request.body.puzzle === firstPuzzle.puzzle), "an older Start receipt cannot clear the newer jump");
    const previousStart = starts().find(request => request.body.puzzle === firstPuzzle.puzzle);
    await act(async () => changeJump({ ...nextJump }));
    await flush();
    const latestStart = starts().filter(request => request.body.puzzle === firstPuzzle.puzzle).at(-1);
    assert.notEqual(latestStart.body.request, previousStart.body.request,
      "a fresh selection of the same displayed puzzle creates a new practice request");
    lostNext = true;
    const beforeFailure = starts().length;
    await act(async () => changeJump({ ...jump }));
    await flush();
    const failedStart = starts()[beforeFailure];
    assert.ok(failedStart && failedStart.body.puzzle === following.puzzle);
    assert.ok(button("Retry"), "an uncertain new Start remains retryable while the old board is blind");
    await click("Retry");
    assert.deepEqual(starts()[beforeFailure + 1], failedStart, "blind-board retry preserves the original request");

    await act(async () => root.render(null));
    globals.indexedDB.clear();
    storage.removeItem("tempo.game-puzzle-play." + dataset);
    requests.splice(0);
    holdTargetStart = true;
    await act(async () => root.render(createElement(Host)));
    await flush();
    const beforeRemount = starts()[0];
    assert.equal(beforeRemount.body.puzzle, following.puzzle);
    await act(async () => root.render(null));
    holdTargetStart = false;
    await act(async () => root.render(createElement(Host)));
    await flush();
    assert.equal(starts().filter(request => request.body.request === beforeRemount.body.request).length, 1,
      "remount cannot replay a physically outstanding foreground Start");
    assert.equal(starts().length, 2, "new mount can select a fresh request in the remaining physical slot");
    const remounted = starts()[1];
    assert.notEqual(remounted.body.request, beforeRemount.body.request);
    await act(async () => { releaseTargetStart(); await new Promise(resolve => setImmediate(resolve)); });
    assert.equal(JSON.parse(storage.getItem("tempo.game-puzzle-play." + dataset)).entry.puzzle, following.puzzle);

    await act(async () => root.render(null));
    globals.indexedDB.clear();
    pendingGameCorrection = false;
    storage.setItem("tempo.game-puzzle-play." + dataset, JSON.stringify({ play: 73, entry: firstPuzzle }));
    await act(async () => root.render(createElement(Notifications, null, createElement(Tactics, { sounds }))));
    await flush();
    await click("From your games");
    await flush();
    assert.ok(button("Reveal answer"));
    assert.equal(JSON.parse(storage.getItem("tempo.game-puzzle-play." + dataset)).checkCorrection, true);
    loseGameCorrectionReply = true;
    await click("Reveal answer");
    assert.ok(pendingGameCorrection);
    assert.ok(button("Retry"));
    await act(async () => root.render(null));
    requests.splice(0);
    await renderJump(false);
    await flush();
    assert.match(document.body.textContent, /Correct the move: Qg7/);
    assert.ok(requests.some(request => request.path === "/api/tactics/plays/73"));
    assert.ok(!requests.some(request => request.path === "/api/tactics/game-puzzles/start"), "an accepted but not yet received correction is restored before another practice jump");


    await act(async () => root.render(null));
    storage.removeItem("tempo.game-puzzle-play." + dataset);
    globals.indexedDB.clear();
    pendingGameCorrection = false;
    alternativeFinish = false;
    requests.splice(0);
    const dashboard = (overlayOpen = false) => act(async () => root.render(createElement(Notifications, null, createElement(Tactics, {
      overlayOpen,
      sounds, openGame: (...args) => opened.push(args), openOpportunity: value => opportunities.push(value),
    }))));
    candidates = [firstPuzzle, following].map(entry =>
      ({ ...entry, dataset, motif: "Mate", played_day: reportDate, swing: 60, major: true, result: "loss" }));
    const shuffle = t.mock.method(Math, "random", () => 0.95);
    await dashboard();
    await flush();
    await click("View period opportunities");
    await act(async () => document.querySelector(".trend-game").click());
    const report = opportunities[0].report;
    assert.deepEqual(opportunities, [{ id: firstPuzzle.game, dataset, ply: firstPuzzle.ply, report }]);
    assert.deepEqual(report.read().data.rows, [{ id: firstPuzzle.game, ply: firstPuzzle.ply, played: "f7f6",
      motif: "Mate", trendOutcome: "Missed", movement: "f7g7", continuation: ["f7g7"] }]);
    await click("Practise recommended set");
    assert.equal(report.read(), null, "a retained opportunity has no report after the last consumer leaves");
    shuffle.mock.restore();
    assert.equal(starts().length, 1);
    assert.equal(starts()[0].body.puzzle, firstPuzzle.puzzle);
    assert.deepEqual(Object.keys(starts()[0].body).sort(), ["dataset", "practice", "puzzle", "request", "revision"]);
    assert.match(document.body.textContent, /Practice · 1 of 2/);
    assert.doesNotMatch(document.body.textContent, /Mate|Hanging piece/);
    await click("Pause set");
    await act(async () => root.render(null));
    await dashboard();
    withheld = true;
    await click("Resume practice set");
    assert.match(document.body.textContent, /Finish Study/);
    assert.equal(button("Reveal answer"), undefined);
    withheld = false;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    await flush();
    assert.equal(starts().length, 1, "a saved play is loaded by identity");
    assert.ok(requests.some(request => request.path === "/api/tactics/plays/73"));
    await click("Reveal answer");
    assert.match(document.body.textContent, /Again · Queued for Study review/);
    assert.match(document.body.textContent, /Mate/);
    lostNext = true;
    await click("Next puzzle");
    const uncertain = starts()[1];
    assert.equal(uncertain.body.puzzle, following.puzzle);
    assert.ok(button("Retry"));
    await act(async () => root.render(null));
    await dashboard();
    await click("Resume practice set");
    assert.equal(starts().length, 3);
    assert.deepEqual(starts()[2], uncertain, "a saved uncertain Start retains the original identity across remount");
    assert.match(document.body.textContent, /Practice · 2 of 2/);
    await click("Reveal answer");
    await click("Finish set");
    assert.match(document.body.textContent, /0 solved · 2 missed · 0 skipped/);
    await click("View game · " + reportDate);
    assert.deepEqual(opened.at(-1), [firstPuzzle.game, firstPuzzle.ply, dataset]);
    await click("Back to dashboard");
    await act(async () => root.render(null));
    t.mock.timers.enable({ apis: ["setTimeout"] });
    await dashboard();
    async function tick(ms) {
      await act(async () => t.mock.timers.tick(ms));
      await flush();
    }
    async function solve() {
      await tick(10);
      const board = document.querySelector('[aria-label="Interactive chessboard"]');
      assert.equal(board.getAttribute("aria-disabled"), "false");
      await act(async () => playBoardMove(window, board, "f7g7"));
      await tick(10);
      await flush();
      assert.ok(button("View source game"));
      assert.equal(button("Next puzzle"), undefined);
    }
    const randomAt = requests.length;
    const savedSet = storage.getItem("tempo.tactical-practice." + dataset);
    const beforeRandom = starts().length;
    await click("Random game puzzle");
    assert.match(document.body.textContent, /No game puzzles match/);
    assert.equal(starts().length, beforeRandom);
    randomEntry = firstPuzzle;
    await click("Retry");
    assert.deepEqual(draws(), reads(randomPath, randomPath));
    assert.equal(starts().length, beforeRandom + 1);
    assert.doesNotMatch(document.body.textContent, /Mate|Hanging piece/);
    await solve();
    await tick(1499);
    assert.equal(draws().length, 2);
    randomEntry = following;
    lostNext = true;
    await tick(1);
    assert.deepEqual(draws().slice(2), reads(randomPath + "&" + new URLSearchParams({
      weights: JSON.stringify(weights), previous: firstPuzzle.puzzle,
    })));
    const interrupted = starts().at(-1);
    assert.equal(interrupted.body.puzzle, following.puzzle);
    assert.ok(button("Retry"));
    await act(async () => root.render(null));
    await dashboard();
    await click("Random game puzzle");
    assert.deepEqual(starts().slice(beforeRandom + 1), [interrupted, interrupted]);
    assert.equal(draws().length, 3);
    await click("Back to dashboard");
    randomEntry = firstPuzzle;
    await click("Random game puzzle");
    pendingGameCorrection = true;
    await click("Reveal answer");
    await tick(3000);
    assert.match(document.body.textContent, /Correct the move/);
    assert.equal(draws().length, 4);
    await act(async () => playBoardMove(window, document.querySelector('[aria-label="Interactive chessboard"]'), "f7g7"));
    await tick(10);
    restoreCorrected = true; // The visibility poll reads the just-accepted correction.
    await tick(800);
    await tick(700);
    assert.ok(button("View source game"));
    assert.equal(button("Next puzzle"), undefined);
    assert.equal(draws().length, 4);
    await dashboard(true);
    await tick(3000);
    assert.equal(draws().length, 4, "covering feedback holds continuation");
    await dashboard();
    await tick(1499);
    assert.equal(draws().length, 4);
    await tick(1);
    assert.equal(draws().length, 5);
    restoreCorrected = false;
    await solve();
    await click("Back to dashboard");
    await tick(3000);
    assert.equal(draws().length, 5, "navigation cancels the successor");
    assert.equal(storage.getItem("tempo.tactical-practice." + dataset), savedSet);
    assert.ok(button("View last set"));
    const randomRequests = requests.slice(randomAt);
    assert.equal(randomRequests.filter(request => request.path === "/api/tactics/plays/move").length, 3);
    assert.equal(randomRequests.filter(request => request.path === "/api/tactics/plays/correction").length, 1);
    const fixed = t.mock.method(Math, "random", () => 0.95);
    await click("Practise recommended set");
    fixed.mock.restore();
    const setStarts = starts().length;
    await solve();
    await tick(1499);
    assert.equal(starts().length, setStarts);
    alternativeFinish = true;
    await tick(1);
    assert.match(document.body.textContent, /Practice · 2 of 2/);
    assert.equal(starts().length, setStarts + 1);
    assert.equal(button("Finish set"), undefined);
    await tick(1500);
    assert.match(document.body.textContent, /2 solved · 0 missed · 0 skipped/);
    assert.equal(starts().length, setStarts + 1, "the last success ends the set");
    alternativeFinish = false;
    await click("Back to dashboard");
    stalePuzzle = true;
    await click("Practise recommended set");
    assert.match(document.body.textContent, /no longer available/);
    await click("Skip unavailable puzzle");
    await click("Skip unavailable puzzle");
    assert.match(document.body.textContent, /0 solved · 0 missed · 2 skipped/);
    stalePuzzle = false;
    await click("Back to dashboard");
    storage.setItem("tempo.game-puzzle-play." + dataset,
      JSON.stringify({ play: 73, entry: firstPuzzle, checkCorrection: true }));
    pendingGameCorrection = true;
    const acceptedStarts = starts().length;
    await click("Practise recommended set");
    assert.match(document.body.textContent, /Correct the move: Qg7/);
    assert.equal(button("Next puzzle"), undefined);
    assert.equal(starts().length, acceptedStarts, "an earlier correction must finish before the first set Start");
    assert.equal(requests.filter(request => request.path === "/api/tactics/plays/move" && !randomRequests.includes(request)).length, 3);
    assert.ok(!requests.some(({path}) => path.startsWith("/api/study") ||
      path.startsWith("/api/tactics/game-puzzles?") || path.includes("/archive") || path.includes("/analysis")),
      "focused practice uses addressed plays only, independent of Study and archive scanning");

    await act(async () => root.render(null));
    const playKey = "tempo.game-puzzle-play." + dataset;
    storage.removeItem(playKey);
    pendingGameCorrection = false;
    await dashboard();
    await click("From your games");
    await click("Game puzzleMove 42022-01-01Practice →");
    await solve();
    restoreSolved = true; // Keep the same play settled during the five-second visible check.
    const beforeSolve = starts().length;
    const retainedPredecessor = storage.getItem(playKey);
    await tick(1300);
    await dashboard(true);
    await tick(2000);
    assert.equal(starts().length, beforeSolve, "Capture holds automatic continuation");
    await dashboard();
    await click("Review solution");
    await tick(2000);
    assert.equal(starts().length, beforeSolve, "solution review holds automatic continuation");
    await click("Close review");
    await tick(1499);
    assert.equal(starts().length, beforeSolve);
    lostNext = true;
    await tick(1);
    assert.equal(starts().length, beforeSolve + 1);
    assert.equal(starts().at(-1).body.puzzle, following.puzzle);
    assert.ok(button("Retry"));
    await tick(2000);
    assert.equal(starts().length, beforeSolve + 1, "an uncertain Start has no second timer");
    await act(async () => root.render(null));
    // Simulate interruption between the successor journal write and clearing
    // the previous tab pointer. Both records survive together.
    storage.setItem(playKey, retainedPredecessor);
    await dashboard();
    await click("From your games");
    await tick(2000);
    assert.deepEqual(starts().slice(beforeSolve), [starts()[beforeSolve], starts()[beforeSolve]],
      "reload redelivers the same Start and never schedules a new one from the completed play");
    assert.equal(JSON.parse(storage.getItem(playKey)).entry.puzzle, following.puzzle);
    assert.ok(button("Reveal answer"));
    restoreSolved = false;
    await click("Back to game puzzles");
    await click("Choose a motif to drill");
    await chooseTheme("Mate in 1");
    await click("Drill Mate in 1");
    await solve();
    const beforePage = starts().length;
    const retainedMotif = storage.getItem(playKey);
    await tick(700);
    await act(async () => root.render(null));
    restoreSolved = true;
    failMotifList = true;
    await dashboard();
    await click("From your games");
    await tick(300);
    await tick(2000);
    assert.equal(starts().length, beforePage);
    assert.ok(button("View source game"), "list failure leaves the saved result visible");
    failMotifList = false;
    const retryAt = requests.length;
    await click("Retry puzzle list");
    const motifPath = "/api/tactics/game-puzzles?dataset=" + dataset + "&motif=Mate+in+1";
    assert.deepEqual(requests.slice(retryAt), reads(motifPath), "retry reloads just the originating list");
    await tick(1499);
    assert.equal(starts().length, beforePage);
    failMotifList = true;
    await tick(1);
    await tick(300);
    assert.match(document.body.textContent, /List unavailable/);
    assert.equal(starts().length, beforePage);
    failMotifList = false;
    holdCursor = true;
    await click("Retry");
    assert.equal(requests.at(-1).path, motifPath + "&after=older-mate");
    assert.equal(typeof releaseCursor, "function");
    await dashboard(true);
    async function visibility(hidden) {
      Object.defineProperty(document, "hidden", { configurable: true, value: hidden });
      await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
      await flush();
    }
    try {
      await visibility(true);
      holdCursor = false;
      await act(async () => releaseCursor());
      await flush();
      assert.equal(starts().length, beforePage, "a late cursor read cannot advance while hidden");
      await visibility(false);
      assert.equal(starts().length, beforePage, "Capture holds the recovered next page");
    } finally {
      delete document.hidden;
    }
    loseCursorStart = true;
    await dashboard();
    await flush();
    assert.equal(starts().length, beforePage + 1, "a restored solved motif follows the issued page cursor once");
    assert.ok(!("misses_only" in starts().at(-1).body), "new motif Starts use the common practice policy");
    assert.match(document.body.textContent, /Lost page Start/);
    await act(async () => root.render(null));
    storage.setItem(playKey, retainedMotif);
    await dashboard();
    await click("From your games");
    await tick(2000);
    assert.deepEqual(starts().slice(beforePage), [starts()[beforePage], starts()[beforePage]],
      "a paged successor resumes through the original Start even with a stale tab pointer");
    assert.equal(JSON.parse(storage.getItem(playKey)).entry.game, "another-game");
    restoreSolved = false;
    await click("Reveal answer");
    await tick(2000);
    assert.equal(starts().length, beforePage + 2);
    await click("Back to game puzzles");
    await chooseTheme("");
    await click("Mate in 1 · QueenMove 42022-01-01Practice →");
    await click("Reveal answer");
    const afterMiss = starts().length;
    await tick(2000);
    assert.equal(starts().length, afterMiss);
    assert.ok(button("Next puzzle"), "misses stay manual even with a successor");

    await act(async () => root.render(null));
    restoreCorrected = true;
    await dashboard();
    await click("From your games");
    await tick(2000);
    assert.equal(starts().length, afterMiss, "a completed correction stays manual on resume");
    const retainedCorrection = storage.getItem(playKey);
    lostNext = true;
    await click("Next puzzle");
    const manual = starts().at(-1);
    assert.equal(manual.body.puzzle, following.puzzle);
    assert.ok(button("Retry"));
    assert.equal(button("Next puzzle"), undefined);
    await tick(2000);
    assert.equal(starts().length, afterMiss + 1);
    await act(async () => root.render(null));
    storage.setItem(playKey, retainedCorrection);
    await dashboard();
    await click("From your games");
    await tick(2000);
    assert.deepEqual(starts().slice(afterMiss), [manual, manual], "only the manual Start is redelivered");
    assert.equal(JSON.parse(storage.getItem(playKey)).entry.puzzle, following.puzzle,
      "the original Start receipt supersedes the corrected predecessor");
    assert.ok(button("Reveal answer"));
    restoreCorrected = false;

    await act(async () => root.render(null));
    restoreSolved = true;
    storage.setItem(playKey, JSON.stringify({ play: 73, entry: { ...firstPuzzle,
      collection: "dataset=" + dataset, revision: "replaced" } }));
    await dashboard();
    await click("From your games");
    await tick(2000);
    assert.ok(button("View source game"));
    assert.equal(starts().length, afterMiss + 2, "no guessed successor after the list replaces the accepted version");
    await act(async () => root.render(null));
    t.mock.timers.reset();

  } finally {
    await act(async () => { root.unmount(); });
    for (const name of Object.keys(globals)) {
      if (previous[name]) Object.defineProperty(globalThis, name, previous[name]);
      else delete globalThis[name];
    }
  }
}
