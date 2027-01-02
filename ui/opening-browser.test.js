import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { Chess } from "chess.js";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { retainContinuation, settleLineSave } from "./src/opening_continuation.js";
import { arrowGeometry, annotateMistake, exerciseMarkingLimit, installBoardGeometry, playBoardMove, pressBoardKey } from "./board-fixture.js";

import { selectionAttempt, commandAttempt } from "./src/api.js";

function disclosureChannels(t) {
  const listeners = new Set();
  const original = globalThis.BroadcastChannel;
  globalThis.BroadcastChannel = class {
    constructor(name) { this.name = name; listeners.add(this); }
    postMessage(data) {
      for (const peer of listeners) if (peer !== this && peer.name === this.name) peer.onmessage?.({ data });
    }
    close() { listeners.delete(this); }
  };
  t.after(() => {
    globalThis.BroadcastChannel = original;
    assert.equal(listeners.size, 0);
  });
}

const caroMoves = ["e2e4", "c7c6", "d2d4", "d7d5", "e4d5", "c6d5", "g1f3", "b8c6", "c2c4", "g8f6", "b1c3"];
const caroSan = ["1. e4", "1… c6", "2. d4", "2… d5", "3. exd5", "3… cxd5", "4. Nf3", "4… Nc6", "5. c4", "5… Nf6", "6. Nc3"];

test("mounted shared position workspace requests its threat during ordinary engine delivery", async t => {
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: fileURLToPath(new URL(".", import.meta.url)), entryPoints: ["src/opening_workspace.jsx"],
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"], write: false,
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const { PositionAnalysis } = module.exports;
  const { window, document } = parseHTML("<html><body><main></main></body></html>");
  t.after(installBoardGeometry(window));
  window.matchMedia = () => ({ matches: true });
  const globals = {
    window, document, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
    ResizeObserver: class { observe() {} disconnect() {} },
  };
  const original = Object.fromEntries(Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
  for (const [key, value] of Object.entries(globals)) {
    Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
  }
  const root = createRoot(document.querySelector("main"));
  const game = new Chess();
  game.move("e4");
  game.move("e5");
  const fen = game.fen();
  const engine = Promise.withResolvers();
  const requests = [];
  t.mock.method(globalThis, "fetch", async (path, request) => {
    const input = request?.body ? JSON.parse(request.body) : null;
    requests.push({ path, input });
    if (path === "/api/openings/similar-moves") return Response.json({
      status: "ranked", coverage: { kind: "gap" }, moves: [{ first_move: "g1f3", san: "Nf3", distance: 2 }],
    });
    if (path === "/api/openings/engine-moves") return engine.promise;
    if (path !== "/api/analysis/threat") return Response.json({ status: "unavailable" });
    const count = requests.filter(request => request.path === "/api/analysis/threat").length;
    return Response.json({ status: count === 1 ? "busy" : "unavailable" });
  });
  const threatRequests = () => requests.filter(request => request.path === "/api/analysis/threat").map(request => request.input);
  const waitForDebounce = () => act(() => new Promise(resolve => setTimeout(resolve, 150)));
  try {
    await act(async () => root.render(createElement(PositionAnalysis, {
      dataset: "profile", fen, color: "white", book: { id: "italian", color: "white" }, active: true, onOpen: assert.fail,
    })));
    await waitForDebounce();
    const board = document.querySelector(".board-display");
    assert.equal(board.dataset.fen, fen);
    assert.equal(requests.filter(request => request.path === "/api/openings/similar-moves").length, 1);
    assert.equal(requests.filter(request => request.path === "/api/openings/engine-moves").length, 1);
    await act(async () => pressBoardKey(window, board, "x"));
    assert.equal(document.querySelector("[data-threat-toggle]").getAttribute("aria-pressed"), "true");
    await waitForDebounce();
    assert.deepEqual(threatRequests(), [{ fen }], "the held ordinary engine request cannot block the threat");
    assert.match(document.body.textContent, /Stockfish is busy/);
    const retry = [...document.querySelectorAll("button")].find(button => button.textContent === "Retry threat");
    assert.ok(retry, "engine admission returns an explicit retryable busy result");
    await act(async () => retry.click());
    await waitForDebounce();
    assert.deepEqual(threatRequests(), [{ fen }, { fen }], "an explicit retry is independent too");
    await act(async () => engine.resolve(Response.json({ status: "unavailable" })));
    await waitForDebounce();
    assert.deepEqual(threatRequests(), [{ fen }, { fen }], "ordinary engine failure does not restart threat");
  } finally {
    await act(async () => root.unmount());
    for (const [key, descriptor] of Object.entries(original)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else delete globalThis[key];
    }
  }
});

test("mounted Openings plays while profile confirmation is pending and restores only an idle matching board", async t => {
  const dir = fileURLToPath(new URL(".", import.meta.url));
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: dir, entryPoints: ["src/opening_browser.jsx"],
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom", "chess.js"], write: false,
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const { OpeningBrowser } = module.exports;
  const departedMoves = ["e2e4", "e7e5", "g1f3"];
  const departedSan = ["1. e4", "1… e5", "2. Nf3"];

  for (const { label, edit, dataset, moves, san, selected, failedCheck, next, matched = 2, pasteBranches, addPlayedLine, enterAtMatch, repliesWithheld, hiddenOptions, transposed, seekHistory, lookupFailure, profileSwitch, namedChoices, deleteLine, deleteAnalysis, deleteRace, externalTrim } of [
    { label: "played move wins over matching storage", edit: "play", dataset: "A", moves: ["a2a3"], san: ["1. a3"], selected: false },
    { label: "starting over counts as an edit", edit: "reset", dataset: "A", moves: [], san: [], selected: false },
    { label: "idle board resumes matching storage", dataset: "A", moves: ["e2e4"], san: ["1. e4"], selected: true },
    { label: "idle board cannot resume another dataset", dataset: "B", moves: [], san: [], selected: false },
    { label: "profile failure and retry preserve local moves", edit: "play", dataset: "A", moves: ["a2a3"], san: ["1. a3"], failedCheck: true },
    { label: "independent transfer survives a stalled and failed book read", dataset: "A",
      moves: departedMoves.slice(0, 2), san: departedSan.slice(0, 2), selected: true, next: ["f1c4"] },
    { label: "mistake notes mount for an exact selected reply", dataset: "A",
      moves: departedMoves.slice(0, 2), san: departedSan.slice(0, 2), selected: true, next: ["f1c4"] },
    { label: "a learner move after the saved line ends is a neutral departure", dataset: "A", moves: departedMoves, san: departedSan, selected: true, next: [] },
    { label: "a differing saved learner reply remains a missed move", dataset: "A", moves: departedMoves, san: departedSan, selected: true, next: ["f1c4"] },
    { label: "protected book results preserve board input and hide claimed departures and authoring", dataset: "A",
      moves: departedMoves, san: departedSan, selected: true, matched: departedMoves.length, next: [], repliesWithheld: true },
    { label: "Browse previews a branch, confirms once, and observes its staged receipt", dataset: "A",
      moves: departedMoves.slice(0, 2), san: departedSan.slice(0, 2), selected: true, next: [], deleteLine: true },
    { label: "accepted trim refreshes the rewound position without truncating local history", dataset: "A",
      moves: departedMoves.slice(0, 2), san: departedSan.slice(0, 2), selected: true, next: [], deleteRace: "sibling" },
    { label: "accepted trim refreshes a remounted Browse controller without redelivery", dataset: "A",
      moves: departedMoves.slice(0, 2), san: departedSan.slice(0, 2), selected: true, next: [], deleteRace: "remount" },
    { label: "accepted trim invalidates the hidden preview before same-profile return", dataset: "A",
      moves: departedMoves.slice(0, 2), san: departedSan.slice(0, 2), selected: true, next: [], deleteRace: "hide" },
    { label: "accepted trim never invalidates a replacement profile", dataset: "A",
      moves: departedMoves.slice(0, 2), san: departedSan.slice(0, 2), selected: true, next: [], deleteRace: "profile" },
    { label: "external trim journal removal invalidates saved moves without a success claim", dataset: "A",
      moves: departedMoves.slice(0, 2), san: departedSan.slice(0, 2), selected: true, next: [], externalTrim: "remove" },
    { label: "external replacement of a trim journal invalidates the old Browse page", dataset: "A",
      moves: departedMoves.slice(0, 2), san: departedSan.slice(0, 2), selected: true, next: [], externalTrim: "replace" },
    { label: "external trim settlement while hidden refreshes the same dataset on return", dataset: "A",
      moves: departedMoves.slice(0, 2), san: departedSan.slice(0, 2), selected: true, next: [], externalTrim: "hidden" },
    { label: "Browse first mount reads the current page after a peer settled a trim", dataset: "A",
      moves: departedMoves.slice(0, 2), san: departedSan.slice(0, 2), selected: true, next: [], externalTrim: "mount" },
    { label: "Browse analysis retains the branch deletion action", dataset: "A",
      moves: departedMoves.slice(0, 2), san: departedSan.slice(0, 2), selected: true, next: [], deleteAnalysis: true },
    { label: "saved move arrows disappear when Study becomes active in visible and hidden tabs", dataset: "A",
      moves: departedMoves.slice(0, 2), san: departedSan.slice(0, 2), selected: true, next: [], hiddenOptions: true },
    { label: "SAN buttons continue past 1024 plies after a transposition", dataset: "A",
      moves: Array(256).fill(["g1f3", "g8f6", "f3g1", "f6g8"]).flat(),
      san: Array.from({ length: 512 }, (_, i) => [`${i+1}. ${i%2 ? "Ng1" : "Nf3"}`, `${i+1}… ${i%2 ? "Ng8" : "Nf6"}`]).flat(),
      selected: true, matched: 1024, next: ["e2e4"] },
    { label: "SAN plays the move and seeking back restores the position lookup", dataset: "A",
      moves: departedMoves.slice(0, 2), san: departedSan.slice(0, 2), selected: true, next: [], seekHistory: true },
    { label: "a transposed position shows SAN moves and studies the browsed route", dataset: "A",
      moves: departedMoves.slice(0, 2), san: departedSan.slice(0, 2), selected: true, next: [], transposed: true },
    { label: "an unavailable position lookup revokes arrows and allows retry", dataset: "A",
      moves: departedMoves.slice(0, 2), san: departedSan.slice(0, 2), selected: true, next: [], lookupFailure: "transport" },
    { label: "a malformed position lookup revokes arrows and allows retry", dataset: "A",
      moves: departedMoves.slice(0, 2), san: departedSan.slice(0, 2), selected: true, next: [], lookupFailure: "malformed" },
    { label: "Browse keeps public choices across selection and disclosure refresh and accepts renamed labels", dataset: "A",
      moves: departedMoves.slice(0, 2), san: departedSan.slice(0, 2), selected: false, next: [], namedChoices: true },
    { label: "the mounted repertoire menu drops names from a replaced profile", dataset: "A",
      moves: departedMoves.slice(0, 2), san: departedSan.slice(0, 2), selected: true, next: [], profileSwitch: true },
    { label: "a matching White repertoire opens the exact edit position", dataset: "A", moves: caroMoves.slice(0, 4),
      san: caroSan.slice(0, 4), selected: false, next: ["b1c3"], matched: 4, enterAtMatch: true },
    { label: "pasted branches include an unsaved learner move played before the paste", dataset: "A",
      moves: ["e2e4", "c7c5", "g1f3"], san: ["1. e4", "1… c5", "2. Nf3"],
      selected: true, next: ["e7e5"], matched: 1, pasteBranches: true },
    { label: "an uncovered repertoire does not offer a played continuation", dataset: "A", moves: caroMoves, san: caroSan,
      selected: true, next: [], matched: null, addPlayedLine: false },
    { label: "an opponent's departure without a played learner reply cannot be added", dataset: "A",
      moves: caroMoves.slice(0, -1), san: caroSan.slice(0, -1), selected: true, next: ["e7e6"], matched: 9, addPlayedLine: false },
    { label: "a played line after a saved opponent reply keeps the later learner move", dataset: "A",
      moves: caroMoves, san: caroSan, selected: true, next: ["e7e6"], matched: 9, addPlayedLine: true },
  ]) {
    await t.test(label, async t => {
      const { window, document } = parseHTML("<html><body><main></main></body></html>");
      t.after(installBoardGeometry(window));
      window.matchMedia = () => ({ matches: true });
      disclosureChannels(t);
      let hidden = false;
      Object.defineProperty(document, "hidden", { configurable: true, get: () => hidden });
      const storageKey = "tempo-opening-browser";
      const savedBook = { id: "old-repertoire", color: "white", example_line: "Saved opening" };
      const savedMoves = next ? moves : ["e2e4"];
      const values = new Map([[storageKey, JSON.stringify({ dataset: "A", game: savedMoves, gamePly: savedMoves.length,
        analysis: repliesWithheld ? { moves: ["e2e4", "e7e5", "f1c4"], ply: 3, sourceLine: { id: "cached-saved-line" } } : null,
        selected: enterAtMatch || namedChoices ? null : savedBook })]]);
      const transfer = label.startsWith("independent transfer");
      const scope = { dataset, repertoire: savedBook.id, color: savedBook.color };
      const pending = { ...scope, request: "a".repeat(32), notes: [{
        fen: new Chess().fen(), movement: "d2d4", expected: 0, note: { text: "Wait", shapes: [] },
      }] };
      if (transfer) values.set("tempo.mistake-import:" + JSON.stringify(scope), JSON.stringify(pending));
      const heldBook = Promise.withResolvers();
      const reads = [];
      const appearanceReads = [];
      const journal = new Map();
      const editCommands = [];
      const writes = [];
      const globals = {
        window, document, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
        requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
        getComputedStyle: () => ({ getPropertyValue: () => "" }),
        ResizeObserver: class { observe() {} disconnect() {} },
        localStorage: { getItem: key => { appearanceReads.push(key); return journal.get(key) ?? null; },
          setItem: (key, value) => journal.set(key, value), removeItem: key => journal.delete(key) },
        navigator: { locks: { request: async (_, options, work) => (work ?? options)({}) } },
        Event: window.Event,
        sessionStorage: {
          getItem: key => { reads.push(key); return values.get(key) ?? null; },
          setItem: (key, value) => { writes.push(key); values.set(key, value); },
          removeItem: key => values.delete(key),
        },
      };
      const previous = Object.fromEntries(Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
      for (const [key, value] of Object.entries(globals)) {
        Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
      }
      const requests = [];
      const noteReads = [];
      const alternatives = [];
      if (label.startsWith("mistake notes")) {
        const play = Chess.prototype.move;
        t.mock.method(Chess.prototype, "move", function (move, ...options) {
          if (this.history().length === 2) alternatives.push(move);
          return play.call(this, move, ...options);
        });
      }
      let holdNote = true;
      let confirmProfile;
      let finishTrim;
      let trimAccepted = externalTrim === "mount";
      const bookReads = [];
      let heldRefresh;
      let studyActive = Boolean(repliesWithheld);
      let bookFailure = null;
      const switchedBook = { id: "new-repertoire", color: "white", example_line: "New profile opening" };
      const actionPage = hiddenOptions || transposed || seekHistory || lookupFailure || deleteLine || deleteAnalysis || deleteRace || externalTrim;
      const branch = { dataset, repertoire: savedBook.id, color: savedBook.color, revision: 7, moves };
      const basis = "a".repeat(64);
      const previewReads = [];
      const receipt = { kind: "branch_trimmed", revision: 8,
        repertoire: { id: savedBook.id, color: savedBook.color } };
      t.mock.method(globalThis, "fetch", (path, request) => {
        requests.push(path);
        if (pasteBranches && path === "/api/openings/pgn") {
          const text = JSON.parse(request.body).pgn;
          if (text.endsWith("cxd4")) {
            const fen = text.match(/\[FEN "([^"]+)"/)?.[1];
            if (!fen) return Response.json({error:"Needs a position"}, {status:400});
            return Response.json({main:{fen, moves:["c5d4"]}, variations:[]});
          }
          const line = reply => ({ fen: new Chess().fen(), moves: [...moves, reply, "d2d4"] });
          return Response.json({ main: line("d7d6"), variations: [line("b8c6")] });
        }
        if (path === "/api/context") return new Promise(resolve => { confirmProfile = resolve; });
        if (transfer && path === "/api/openings/mistake-notes?" + new URLSearchParams(scope)) {
          return Response.json({ lines: [{ moves: ["e2e4"] }], notes: [] });
        }
        if (transfer && path === "/api/openings/mistake-notes") {
          assert.deepEqual(JSON.parse(request.body), pending);
          return Response.json({ request: pending.request, saved: 1 });
        }
        if (path.startsWith("/api/openings/mistake?")) {
          noteReads.push(request.signal);
          if (holdNote) return new Promise(resolve => request.signal.addEventListener("abort", resolve));
          const query = Object.fromEntries(new URL(path, "https://tempo.test").searchParams);
          return Response.json({ ...query, revision: 0, note: { text: "", shapes: [] } });
        }
        if (["/api/study/next", "/api/study/opening-line"].includes(path)) return Response.json({});
        if (path === "/api/study/mistake") {
          const command = JSON.parse(request.body);
          assert.equal(command.browse.movement, "g1f3");
          assert.equal(command.note.text, "My draft", "the matching note restores the draft after disclosure");
          assert.match(command.request, /^[a-f0-9]{32}$/);
          return Response.json({request: command.request, status: "conflict", revision: 1,
            note: {text: "Another note", shapes: [["f3", null]]}});
        }
        if (path === "/api/openings/browse") {
          const input = JSON.parse(request.body);
          bookReads.push(input);
          if (heldRefresh) { heldRefresh.signal = request.signal; return heldRefresh.promise; }
          if (transfer) return heldBook.promise;
          if (bookFailure === "transport") {
            return Response.json({ error: "Book lookup unavailable." }, { status: 502 });
          }
          if (bookFailure === "malformed") {
            return Response.json({ kind: "page", disclosure_basis: "before-study", books: {} });
          }
          if (namedChoices) {
            const choices = input.book ? [{ ...savedBook, example_line: "Renamed opening" }]
              : [savedBook, { id: "other", color: "white", example_line: "Second opening" }];
            return Response.json({
              kind: "page", disclosure_basis: studyActive ? "protected" : "public", replies_withheld: studyActive,
              books: choices.map(repertoire => ({ repertoire, matched, next: [], lines: [] })),
            });
          }
          if (pasteBranches && input.moves.length === 5) {
            return Response.json({kind:"page", disclosure_basis:"before-study", books:[{
              repertoire:savedBook, revision:7, matched:5, covered:5, in_book:true, saved_last:true,
              next:["c5d4"], departure_next:[], lines:[],
            }]});
          }
          const covered = matched === null ? null : Math.min(matched, input.moves.length);
          const inBook = covered === input.moves.length || Boolean(actionPage);
          const choices = input.moves.length === 1 ? (trimAccepted ? ["c7c5"] : ["e7e5"]) :
            input.moves.length === 2 ? (trimAccepted ? ["f1c4"] : ["g1f3", "f1c4"]) : ["b8c6"];
          return Promise.resolve(Response.json({
            kind: "page", disclosure_basis: studyActive ? "after-study" : "before-study",
            replies_withheld: studyActive,
            books: next ? [{ revision: 7 + Number(trimAccepted), spar_basis:"current-book",
              repertoire: input.dataset === "B" ? switchedBook : savedBook,
              matched: transposed ? 1 : covered, covered: actionPage ? input.moves.length : covered,
              in_book: inBook, saved_last: inBook && input.moves.length > 0,
              next: actionPage ? choices : inBook ? next : [],
              departure_next: inBook ? [] : next, lines: [] }] : [],
          }));
        }
        if (["/api/openings/edit/branch-preview", "/api/openings/edit"].includes(path) && (deleteLine || deleteRace || deleteAnalysis)) {
          const command = JSON.parse(request.body);
          if (path === "/api/openings/edit/branch-preview") {
            previewReads.push(command);
            return Response.json({ kind: "branch_preview", basis, revision: command.revision,
              lines: 3, archived: 1, removed: 2, shared: 4 });
          }
          editCommands.push(command);
          if (deleteRace) return new Promise(resolve => { finishTrim = () => { trimAccepted = true; resolve(Response.json(receipt)); }; });
          return Response.json({ kind: "pending", command: "e".repeat(64) }, {status:202});
        }
        if (path === "/api/openings/edit/status?dataset=A&command=" + "e".repeat(64)) {
          trimAccepted = true;
          return Response.json({ kind: "saved", receipt });
        }
        if (String(path).startsWith("https://explorer.lichess.org/masters?")) return Response.json({ moves: [] });
        if (path === "/api/openings/explorer") return Response.json({ kind: "needs_token" });
        if (path === "/api/openings/maia") return Response.json({ kind: "unavailable" });
        if (path === "/api/openings/engine-moves" || path === "/api/openings/similar-moves") {
          return Response.json({ status: "unavailable" });
        }
        assert.fail("Unexpected request " + path);
      });
      const root = createRoot(document.querySelector("main"));
      const board = () => document.querySelector('[aria-label="Interactive chessboard"]');
      const played = () => [...document.querySelectorAll('[aria-label="Game moves"] button')].map(button => button.textContent);
      const button = label => [...document.querySelectorAll("button")].find(button => (button.textContent === label || button.dataset.san === label));
      const click = label => { assert.ok(button(label) && !button(label).disabled, label); button(label).click(); };
      async function waitForBook(count) {
        for (let tick = 0; tick < 50 && bookReads.length < count; tick += 1) {
          await act(() => new Promise(resolve => setTimeout(resolve, 10)));
        }
        assert.equal(bookReads.length, count);
      }
      const sparStarts = [];
      const drafts = [];
      const studyStarts = [];
      const coverageStarts = [];
      try {
        const render = (overlayOpen = false) => root.render(createElement(OpeningBrowser, {
          sounds: { cancel() {}, play() {} }, overlayOpen, onSparLine: start => sparStarts.push(start),
          onStudyOpening: start => studyStarts.push(start), onDraft: draft => drafts.push(draft), onCoverage: start => coverageStarts.push(start),
        }));
        await act(async () => render());
        assert.equal(board()?.getAttribute("aria-disabled"), "false", "board can play before profile confirmation");
        assert.deepEqual(played(), []);
        assert.equal(document.querySelector('[aria-label="Repertoire"]').options.length, 1);
        if (edit) {
          await act(async () => playBoardMove(window, board(), "a2a3"));
          // Chessground delivers a selected move asynchronously.
          await act(() => new Promise(resolve => setTimeout(resolve, 5)));
          assert.deepEqual(played(), ["1. a3"]);
          if (edit === "reset") {
            await act(async () => click("Start over"));
            assert.deepEqual(played(), []);
          }
        }
        assert.deepEqual(requests, ["/api/context"]);
        assert.deepEqual(reads, [], "saved board context waits for dataset confirmation");
        assert.ok(appearanceReads.length > 0);
        assert.deepEqual([...new Set(appearanceReads)], ["tempo-v2-analysis-arrow-limit"],
          "only the browser-local display preference may be read before dataset confirmation");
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
        assert.deepEqual(persisted.selected, selected ? { id:savedBook.id, color:savedBook.color } : null);
        await waitForBook(1);
        assert.deepEqual(bookReads[0], { dataset, moves, book: selected ? { id: savedBook.id, color: savedBook.color } : null, ...(selected && { projection: "position" }) });
        assert.deepEqual(requests, failedCheck
          ? ["/api/context", "/api/context", "/api/openings/browse"]
          : ["/api/context", "/api/openings/browse"]);
        if (transfer) {
          assert.ok(button("Retry note import"), "recovery remains available while Browse waits");
          await act(async () => click("Export repertoire PGN"));
          assert.equal(requests.at(-1), "/api/openings/mistake-notes?" + new URLSearchParams(scope));
          await act(async () => heldBook.resolve(Response.json({ error: "Book unavailable" }, { status: 502 })));
          assert.ok(button("Retry book lookup"));
          assert.ok(button("Export repertoire PGN"));
          await act(async () => click("Retry note import"));
          assert.equal(requests.at(-1), "/api/openings/mistake-notes");
          assert.equal(values.has("tempo.mistake-import:" + JSON.stringify(scope)), false);
          assert.equal(bookReads.length, 1);
          return;
        }
        if (label.startsWith("mistake notes")) {
          const summaries = [...document.querySelectorAll("summary")];
          assert.ok(summaries.some(node => node.textContent === "Mistake notes"));
          assert.ok(summaries.some(node => node.textContent === "Repertoire PGN and mistake notes"));
          const outer = summaries.find(node => node.textContent === "Mistake notes").parentNode;
          assert.deepEqual(alternatives, [], "a closed picker plays no alternative moves");
          assert.equal(outer.querySelector("details"), null);
          const toggle = (node, open) => act(async () => {
            node.open = open;
            node.dispatchEvent(new window.Event("toggle"));
          });
          await toggle(outer, true);
          assert.deepEqual(alternatives, [], "the open picker reuses legal SAN");
          const details = [...outer.querySelectorAll("summary")].find(node => node.textContent === "Nf3").parentNode;
          await toggle(details, true);
          assert.equal(noteReads.length, 1);
          await toggle(outer, false);
          assert.ok(noteReads[0].aborted, "collapsing the picker cancels the selected read");
          assert.equal(outer.querySelector("details"), null);
          await act(async () => render(true));
          await toggle(outer, true);
          assert.equal(noteReads.length, 1, "the overlay prevents a new note read");
          assert.equal(outer.querySelector("details"), null);
          await act(async () => render(false));
          assert.equal(noteReads.length, 2);
          await act(async () => render(true));
          assert.ok(noteReads[1].aborted, "covering the page cancels the current read");
          holdNote = false;
          await act(async () => render(false));
          await act(async () => click("Add note for Nf3"));
          const noteBoard = () => document.querySelector('[aria-label="Mistake note"] .tempo-board');
          const initial = noteBoard().dataset.orientation;
          await act(async () => pressBoardKey(window, noteBoard().querySelector("cg-board"), "f"));
          assert.notEqual(noteBoard().dataset.orientation, initial);
          let markings;
          await act(async () => { markings = annotateMistake(window); });
          assert.notEqual(noteBoard().dataset.orientation, initial, "draft edits preserve a flipped board");
          await exerciseMarkingLimit(window, act);
          const draft = () => document.querySelector('[aria-label="Mistake note"] textarea');
          await act(async () => {
            draft().value = "My draft";
            draft().dispatchEvent(new window.Event("input", { bubbles: true }));
          });
          hidden = true;
          await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
          assert.equal(draft(), null, "a hidden tab drops the public book");
          hidden = false;
          await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
          await act(async () => confirmProfile(Response.json({ dataset })));
          await waitForBook(2);
          assert.ok(draft(), "the editor returns after disclosure");
          await act(async () => click("Save"));
          assert.match(document.body.textContent, /Another note/);
          assert.ok(document.querySelector('[aria-label="Mistake note"] fieldset').hasAttribute("disabled"));
          const recovery = "tempo.mistake-note:" + JSON.stringify(dataset);
          assert.deepEqual(JSON.parse(values.get(recovery)).command.note.shapes, markings);
          assert.equal(JSON.parse(values.get(recovery)).command.note.text, "My draft");
          await act(async () => click("Use saved note"));
          assert.equal(values.has(recovery), false);
          assert.ok(button("Edit note"));
          return;
        }
        if (pasteBranches) {
          await act(async () => click("Paste PGN"));
          await act(async () => {
            const input = document.querySelector(".analysis-pgn textarea");
            input.value = "2...d6 (2...Nc6 3.d4) 3.d4";
            input.dispatchEvent(new window.Event("input", { bubbles: true }));
          });
          await act(async () => click("Import PGN branches"));
          await waitForBook(2);
          await act(() => new Promise(resolve => setTimeout(resolve, 25)));
          assert.deepEqual([...new Set(requests)], ["/api/context", "/api/openings/browse", "/api/openings/pgn"]);
          assert.equal(document.querySelector(".book-options button")?.textContent, "cxd4");
          assert.equal([...document.querySelectorAll(".cg-shapes g path[filter]")].map(arrowGeometry)
            .filter(arrow => arrow.color === "#4e7ca8").length, 1);
          if (button("Paste PGN")) await act(async () => click("Paste PGN"));
          await act(async () => {
            const input = document.querySelector(".analysis-pgn textarea");
            input.value = "cxd4";
            input.dispatchEvent(new window.Event("input", { bubbles: true }));
          });
          await act(async () => click("Import PGN branches"));
          await waitForBook(3);
          await act(async () => click("Add branches to repertoire"));
          assert.deepEqual(drafts[0].moves, [...moves, "d7d6", "d2d4", "c5d4"]);
          assert.equal(drafts[0].start_at, 2);
          assert.equal(drafts[0].destination.id, savedBook.id);
          assert.deepEqual(drafts[0].variations, [[...moves, "b8c6", "d2d4"]]);
          return;
        }
        if (moves.length === 1024) {
          assert.equal(document.querySelector(".book-options button").disabled, false);
          assert.doesNotMatch(document.body.textContent, /Move limit reached/);
          return;
        }
        if (repliesWithheld) {
          assert.ok([...document.querySelectorAll("summary")].some(node => node.textContent === "Repertoire PGN and mistake notes"));
          assert.ok([...document.querySelectorAll("summary")].every(node => node.textContent !== "Mistake notes"));
          await act(async () => click("Save as Spar line"));
          assert.deepEqual(sparStarts, [{dataset,repertoire:savedBook.id,color:savedBook.color,moves}]);
          assert.equal(persisted.analysis, null, "a previously viewed server example needs a fresh disclosed read");
          assert.deepEqual(played(), departedSan, "the user's own board remains available");
          assert.match(document.body.textContent, /Saved replies are hidden during your active Study exercise/);
          assert.doesNotMatch(document.body.textContent, /Book ends here|First move out of book/);
          assert.equal(button("Save continuation"), undefined);
          assert.equal(button("Delete from here…"), undefined);
          assert.equal(button("Study this line"), undefined);
          await act(async () => click("Analyze position"));
          assert.equal(button("Add to repertoire"), undefined);
          assert.equal(button("Check coverage from here"), undefined);
          assert.equal(board().getAttribute("aria-disabled"), "false", "local exploration stays available");
          assert.deepEqual(drafts, []);
        } else if (actionPage) {
          const options = () => [...document.querySelectorAll(".book-options button")].map(item => item.textContent);
          const arrows = async () => {
            await act(() => new Promise(resolve => setTimeout(resolve, 15)));
            return [...document.querySelectorAll(".cg-shapes g path[filter]")].map(arrowGeometry)
              .filter(arrow => arrow.color === "#4e7ca8").length;
          };
          const preview = () => document.querySelector('[aria-label="Delete moves from repertoire"]');
          assert.deepEqual(options(), trimAccepted ? ["Bc4"] : ["Nf3", "Bc4"]);
          assert.equal(await arrows(), options().length);
          assert.doesNotMatch(document.body.textContent, /Gap continuation|Delete from a move onward|More saved lines/);
          assert.ok(button("Paste PGN"));
          if (deleteLine || deleteRace || deleteAnalysis) {
            if (deleteAnalysis) await act(async () => click("Analyze position"));
            await act(async () => click("Delete from here…"));
            assert.deepEqual(previewReads, [branch]);
            assert.match(preview().textContent, /Delete from 1… e5.*Affected lines3.*Practice positions removed2.*Shared positions kept4/);
            assert.deepEqual(editCommands, []);
            if (!deleteRace) {
              await act(async () => click("Cancel"));
              assert.equal(preview(), null);
              assert.deepEqual(editCommands, []);
              if (deleteAnalysis) return;
              await act(async () => click("Delete from here…"));
            }
            await act(async () => click("Confirm deletion"));
            assert.equal(editCommands.length, 1);
            assert.match(editCommands[0].request, /^[a-f0-9-]{36}$/);
            assert.deepEqual(editCommands[0], { ...branch, kind:"trim_branch", request: editCommands[0].request, preview:basis });
            if (deleteRace) {
              assert.deepEqual(JSON.parse(journal.get("tempo-line-edit:A")).command, editCommands[0]);
              if (deleteRace === "sibling") {
                assert.ok(button("Saving…")?.disabled);
                await act(async () => click("1. e4"));
                await waitForBook(2);
              } else if (deleteRace === "remount") {
                await act(async () => root.render(null));
                await act(async () => render());
                await act(async () => confirmProfile(Response.json({ dataset })));
                await waitForBook(2);
                await act(async () => click("Retry deletion"));
                assert.equal(editCommands.length, 1, "retry joins the active delivery");
              } else {
                hidden = true;
                await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
                assert.equal(button("Delete from here…"), undefined);
                if (deleteRace === "profile") {
                  hidden = false;
                  await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
                  await act(async () => confirmProfile(Response.json({ dataset: "B" })));
                  await waitForBook(2);
                }
              }
              await act(async () => finishTrim());
              if (deleteRace === "hide") {
                hidden = false;
                await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
                await act(async () => confirmProfile(Response.json({ dataset })));
              }
            } else assert.equal(requests.filter(path => path.startsWith("/api/openings/edit/status?")).length, 1);
            assert.equal(journal.size, 0);
            assert.equal(editCommands.length, 1);
            await waitForBook(["remount","sibling"].includes(deleteRace) ? 3 : 2);
            assert.equal(preview(), null);
            if (deleteRace === "profile") {
              assert.doesNotMatch(document.body.textContent, /Moves deleted from/);
              assert.equal(bookReads[1].dataset, "B");
            } else {
              assert.match(document.body.textContent, /Moves deleted from 1… e5/);
              assert.deepEqual(played(), deleteRace === "sibling" ? san : ["1. e4"]);
              assert.deepEqual(bookReads.at(-1).moves, ["e2e4"]);
              assert.deepEqual(options(), ["c5"]);
            }
          } else if (externalTrim) {
            if (externalTrim === "mount") return;
            const peer = { name: "Disclosed saved example", expectedRepertoire: { id: savedBook.id, color: savedBook.color },
              expectedArchived: false, command: { kind: "trim_route", dataset, line_id: "disclosed-line", revision: 7, moves: ["e2e4"] } };
            function storageChange(key, oldValue, newValue) {
              if (newValue === null) journal.delete(key); else journal.set(key, newValue);
              const event = new window.Event("storage");
              Object.assign(event, { key, oldValue, newValue });
              window.dispatchEvent(event);
            }
            await act(async () => storageChange("unrelated", JSON.stringify(peer), null));
            await act(async () => storageChange("tempo-line-edit:B", JSON.stringify({ ...peer, command: { ...peer.command, dataset: "B" } }), null));
            await act(() => new Promise(resolve => setTimeout(resolve, 100)));
            assert.equal(bookReads.length, 1, "unrelated keys and datasets cannot invalidate this page");
            const key = "tempo-line-edit:A";
            const raw = JSON.stringify(peer);
            await act(async () => storageChange(key, null, raw));
            assert.ok(button("Retry deletion"));
            if (externalTrim === "hidden") {
              hidden = true;
              await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
            }
            const replacement = externalTrim === "replace" ? JSON.stringify({ name: "Other edit", command: {
              kind: "edit_route", dataset, line_id: "sibling-line", revision: 8, moves: ["e2e4"] } }) : null;
            trimAccepted = true;
            await act(async () => storageChange(key, raw, replacement));
            assert.deepEqual(options(), [], "external trim settlement revokes the old options");
            if (externalTrim === "hidden") {
              hidden = false;
              await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
              await act(async () => confirmProfile(Response.json({ dataset })));
            }
            await waitForBook(2);
            assert.deepEqual(options(), ["Bc4"]);
            assert.equal(button("Retry deletion"), undefined);
            assert.doesNotMatch(document.body.textContent, /Moves deleted from/);
            assert.deepEqual(editCommands, []);
          } else if (hiddenOptions) {
            heldRefresh = Promise.withResolvers();
            await act(async () => { await selectionAttempt("study/next", {}); });
            assert.deepEqual(options(), [], "visible Browse revokes before refresh");
            assert.equal(await arrows(), 0);
            await waitForBook(2);
            const stale = heldRefresh;
            heldRefresh = null;
            studyActive = true;
            await act(async () => { await selectionAttempt("study/next", {}); });
            assert.equal(stale.signal.aborted, true);
            await act(() => new Promise(resolve => setTimeout(resolve, 100)));
            assert.equal(bookReads.length, 2, "the aborted refresh still holds its slot");
            assert.deepEqual(options(), []);
            await act(async () => stale.resolve(Response.json({ kind: "page", disclosure_basis: "old",
              books: [{ repertoire: savedBook, next: ["g1f3"], matched: 2, in_book: true }] })));
            await waitForBook(3);
            assert.deepEqual(options(), []);
            assert.match(document.body.textContent, /Saved replies are hidden/);
            assert.deepEqual(played(), san);
            studyActive = false;
            await act(async () => { await commandAttempt("study/opening-line", {}); });
            await waitForBook(4);
            assert.deepEqual(options(), ["Nf3", "Bc4"]);
            hidden = true;
            await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
            assert.equal(await arrows(), 0);
            studyActive = true;
            hidden = false;
            await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
            await act(async () => confirmProfile(Response.json({ dataset })));
            await waitForBook(5);
            assert.match(document.body.textContent, /Saved replies are hidden during your active Study exercise/);
            assert.deepEqual(options(), []);
            assert.equal(await arrows(), 0);
            assert.equal(button("Study this line"), undefined);
            assert.equal(button("Delete from here…"), undefined);
            assert.deepEqual(played(), san);
          } else if (seekHistory) {
            await act(async () => click("Nf3"));
            assert.deepEqual(options(), []);
            await waitForBook(2);
            assert.deepEqual(bookReads[1].moves, departedMoves);
            assert.deepEqual(options(), ["Nc6"]);
            await act(async () => click("1… e5"));
            await waitForBook(3);
            assert.deepEqual(bookReads[2].moves, moves);
            assert.deepEqual(options(), ["Nf3", "Bc4"]);
            assert.equal(await arrows(), 2);
            await act(async () => click("Bc4"));
            await waitForBook(4);
            assert.deepEqual(bookReads[3].moves, [...moves, "f1c4"]);
          } else if (transposed) {
            await act(async () => click("Study this line"));
            assert.deepEqual(studyStarts, [{ ...branch, name: savedBook.example_line }]);
            assert.equal(button("Save continuation"), undefined);
          } else if (lookupFailure) {
            bookFailure = lookupFailure;
            await act(async () => click("Nf3"));
            await waitForBook(2);
            assert.equal(await arrows(), 0);
            assert.deepEqual(played(), departedSan);
            assert.match(document.querySelector('[role="alert"]').textContent,
              lookupFailure === "malformed" ? /saved lines could not be verified/ : /Book lookup unavailable/);
            bookFailure = null;
            await act(async () => click("Retry book lookup"));
            await waitForBook(3);
            assert.deepEqual(options(), ["Nc6"]);
            assert.equal(await arrows(), 1);
          }
        } else if (namedChoices) {
          const labels = () => [...document.querySelector('[aria-label="Repertoire"]').options].map(item => item.textContent);
          const expected = name => ["All repertoires", name + " (white)", "Second opening (white)"];
          assert.deepEqual(labels(), expected("Saved opening"));
          assert.ok(button("Second opening (white)"));
          studyActive = true;
          await act(async () => click("Saved opening (white)"));
          assert.deepEqual(labels(), expected("Saved opening"), "pending selection keeps both saved names");
          await waitForBook(2);
          assert.deepEqual(bookReads[1].book, { id: savedBook.id, color: savedBook.color });
          assert.deepEqual(labels(), expected("Renamed opening"));
          assert.match(document.body.textContent, /Saved replies are hidden/);
          hidden = true;
          await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
          hidden = false;
          await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
          assert.deepEqual(labels(), ["All repertoires"]);
          await act(async () => confirmProfile(Response.json({ dataset })));
          await waitForBook(3);
          assert.deepEqual(labels(), expected("Renamed opening"), "confirmed same profile retains both names");
        } else if (profileSwitch) {
          const choices = () => document.querySelector('[aria-label="Repertoire"]').textContent;
          assert.match(choices(), /Saved opening/);
          hidden = true;
          await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
          hidden = false;
          await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
          assert.doesNotMatch(choices(), /Saved opening/, "pending profile verification cannot display the old repertoire name");
          assert.deepEqual(played(), san, "profile verification preserves the locally entered board");
          await act(async () => confirmProfile(Response.json({ error: "Profile check unavailable." }, { status: 500 })));
          assert.doesNotMatch(choices(), /Saved opening/, "unconfirmed context cannot display a cached repertoire name");
          await act(async () => click("Retry profile"));
          await act(async () => confirmProfile(Response.json({ dataset: "B" })));
          await waitForBook(2);
          assert.match(choices(), /New profile opening/);
          assert.doesNotMatch(choices(), /Saved opening/, "the replacement profile has only its own repertoire names");
        } else if (enterAtMatch) {
          await act(async () => click("Saved opening (white)"));
          await waitForBook(2);
          assert.deepEqual(bookReads[1], { dataset, moves, book: { id: savedBook.id, color: savedBook.color }, projection:"position" });
          assert.ok(button("Nc3"));
          await act(async () => click("Analyze position"));
          await act(async () => click("Replace Nc3 and its variations"));
          assert.match(document.body.textContent, /Choose the new reply from Move analysis/);
          await act(async () => click("Check coverage from here"));
          const [start] = coverageStarts;
          assert.deepEqual(start, { dataset, book: { id: savedBook.id, color: savedBook.color },
            route: { fen: new Chess().fen(), moves } });
          await act(async () => click("Review marking 2… d5 outside repertoire"));
          assert.deepEqual(coverageStarts[1], { dataset, outside: {
            color: savedBook.color, target: savedBook.id, name: savedBook.example_line,
            route: { fen: new Chess().fen(), moves: moves.slice(0, -1) }, movement: moves.at(-1),
          } });
          const exportLink = [...document.querySelectorAll("a")].find(link => link.textContent === "Analyze on Lichess");
          const lichessRoute = new Chess();
          lichessRoute.loadPgn(decodeURIComponent(new URL(exportLink.href).pathname.split("/pgn/")[1]));
          assert.deepEqual(lichessRoute.history(), ["e4", "c6", "d4", "d5"]);
          assert.equal(new URL(exportLink.href).searchParams.get("color"), "white");
          assert.deepEqual(requests.filter(path => path === "/api/context" || path === "/api/openings/browse"),
            ["/api/context", "/api/openings/browse", "/api/openings/browse"]);
        } else if (addPlayedLine !== undefined) {
          const playedLineActions = [...document.querySelectorAll("button")]
            .filter(element => element.textContent === "Save continuation");
          assert.equal(playedLineActions.length, Number(addPlayedLine));
          if (addPlayedLine) {
            await act(async () => click("Review marking 6. Nc3 outside repertoire"));
            assert.deepEqual(coverageStarts[0], { dataset, outside: {
              color: savedBook.color, target: savedBook.id, name: savedBook.example_line,
              route: { fen: new Chess().fen(), moves: moves.slice(0, -1) }, movement: moves.at(-1),
            } });
            await act(async () => click("Save continuation"));
            assert.deepEqual(drafts[0].moves, caroMoves);
            assert.equal(drafts[0].start_at, 10, "the anchor includes the opponent's departure");
            assert.equal(drafts[0].possibleReplacement, false);
          } else if (matched === null) {
            await act(async () => click("Analyze position"));
            await act(async () => click("Add to repertoire"));
            assert.deepEqual(drafts[0].moves, moves, "analysis can still add a standard-start line to this repertoire");
            assert.equal(drafts[0].start_at, 0);
          }
        } else if (next) {
          const hasSavedReply = next.length > 0;
          assert.equal(Boolean(button("Review your missed move")), hasSavedReply, "only a saved reply can be missed");
          assert.match(document.body.textContent, /Unsaved continuation/);
          assert.ok(button(hasSavedReply ? "Replace Bc4 with Nf3" : "Save continuation"));
          await act(async () => click(hasSavedReply ? "Review your missed move" : "Analyze departure"));
          await waitForBook(2);
          assert.deepEqual(bookReads[1].moves, moves.slice(0, 2), "analysis rewinds to the learner's decision");
          await act(async () => click("Try your game move · Nf3"));
          await waitForBook(3);
          assert.deepEqual(bookReads[2].moves, moves);
          await act(async () => click(hasSavedReply ? "Replace Bc4 with Nf3" : "Add to repertoire"));
          assert.equal(drafts.length, 1);
          assert.deepEqual(drafts[0].moves, moves);
          assert.equal(drafts[0].start_at, 2);
          assert.equal(drafts[0].possibleReplacement, hasSavedReply);
        }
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

test("mounted App fences opening drafts and resumes post-settlement edits across navigation and reload", { timeout: 30000 }, async t => {
  const dir = fileURLToPath(new URL("./src", import.meta.url));
  const source = await readFile(new URL("./src/main.jsx", import.meta.url), "utf8");
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: dir,
    stdin: { contents: source.slice(0, source.indexOf('\nconst root = document.getElementById("root")')) +
      "\nexport { App, Notifications };", resolveDir: dir, loader: "jsx" },
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"], loader: { ".css": "empty" }, write: false,
  });
  const { window, document } = parseHTML("<html><body><div id='root'></div></body></html>");
  t.after(installBoardGeometry(window));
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
  let replacementCleanupFails = false;
  let holdContinuationWrite = false;
  let releaseContinuationWrite;
  let continuationLockHeld = false;
  let continuationQueue = Promise.resolve();
  let holdLineEditWrite = false;
  let releaseLineEditWrite;
  let holdTrimLocks = false;
  const heldTrimLocks = [];
  const storage = values => ({
    getItem: key => values.get(key) ?? null,
    setItem: (key, value) => {
      if (replacementCleanupFails && values === local && key === journalKey && !JSON.parse(value).replacementEntry) {
        throw new Error("Fixture continuation storage failure");
      }
      values.set(key, value);
    },
    removeItem: key => values.delete(key),
  });
  const globals = {
    window, document, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
    Event: window.Event, navigator: { locks: { request: async (key, options, callback) => {
      const write = typeof options === "function" ? options : callback;
      if (key === journalKey) {
        const enqueue = () => {
          const result = continuationQueue.then(async () => {
            continuationLockHeld = true;
            try { return await write({}); }
            finally { continuationLockHeld = false; }
          });
          continuationQueue = result.catch(() => {});
          return result;
        };
        if (holdContinuationWrite) {
          return new Promise((resolve, reject) => { releaseContinuationWrite = () => enqueue().then(resolve, reject); });
        }
        return enqueue();
      }
      if (key === "tempo-line-edit:A" && holdTrimLocks) {
        return new Promise((resolve, reject) => heldTrimLocks.push(() => Promise.resolve().then(() => write({})).then(resolve, reject)));
      }
      if (key === "tempo-line-edit:A" && holdLineEditWrite) {
        return new Promise((resolve, reject) => { releaseLineEditWrite = () => Promise.resolve().then(() => write({})).then(resolve, reject); });
      }
      return write({});
    } } },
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
  let switchAfterPatternGame = false;
  let staleFeedbackRead;
  let uncoveredMoveLabel = "Nf6";
  let chooseGameRepertoire = true;
  const gameRoute = { fen: "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1",
    moves: ["e2e4", "e7e5", "g1f3", "g8f6"] };
  const deliveries = [];
  let branchPgn = null;
  let releaseBranchPgn;
  const similar = [];
  const repertoireReads = [];
  const feedbackRequests = [];
  const engineRequests = [];
  const threatRequests = [];
  const suggestedLine = ["f3e5", "d7d6", "e5f3", "f6e4", "d2d4", "d6d5", "f1d3", "f8d6",
    "e1g1", "e8g8", "c2c4", "c7c6"];
  let engineFixture = false;
  let engineUnavailable = true;
  const savedLineReads = [];
  const renameReads = [];
  let switchAfterRename = false;
  let foreignSavedLinePage = false;
  disclosureChannels(t);
  let heldList;
  let withheldSavedLinePage = false;
  let savedLineBasis = "first disclosure";
  let legacyAllowed = true;
  let savedLineRevision = 3;
  let nestedSavedLineReads = 0;
  let changedSavedLinePage = false;
  let unavailableSavedLinePage = false;
  let libraryHidden = false;
  Object.defineProperty(document, "hidden", { configurable: true, get: () => libraryHidden });
  let replacementCase;
  let resolveReplacement;
  let manualGame;
  let browseHandoff;
  const comparisonNoteReads = [];
  const sicilianEntry = ["e2e4", "c7c5", "g1f3", "b8c6"];
  const nearbySicilian = { card: "c".repeat(64), version: "opening:1:similar" };
  const acceptedSicilian = [...sicilianEntry, "c2c3"];
  let acceptedStartMode = false;
  const savedStartReads = [];
  const savedStartSources = [];

  let holdConflictRead = false;
  let releaseConflictRead;
  let conflictSignal;
  let saveOpeningReply;
  let resolveOpeningSave;
  let resolveAnchor;
  let holdAnchor = false;
  const replacementRequests = [];
  const replacementStatus = "a".repeat(64);
  const unexpected = [];
  const staleFeedback = () => Response.json({ code: "stale_dataset", error: "Dataset changed." }, { status: 409 });
  t.mock.method(globalThis, "fetch", async (path, request) => {
    const url = new URL(path, "http://tempo.test");
    if (acceptedStartMode && (url.hostname === "explorer.lichess.org" ||
        /\/openings\/(engine-moves|similar-moves|maia|explorer)$/.test(url.pathname))) {
      savedStartSources.push(url.pathname);
    }
    if (url.hostname === "explorer.lichess.org") return Response.json({ moves: [] });
    switch (url.pathname) {
      case "/api/openings/consistency/disclosure": return Response.json({ dataset, disclosure_basis: savedLineBasis, legacy_drafts_allowed: legacyAllowed });
      case "/api/study/next":
      case "/api/study/opening-line": return Response.json({});
      case "/api/spar": return Response.json({ lines: [], games: [] });
      case "/api/context": return holdContext
        ? new Promise(resolve => { confirmContext = (response = Response.json({ dataset })) => resolve(response); })
        : Response.json({ dataset });
      case "/api/openings/mistake":
        comparisonNoteReads.push(request.signal);
        return new Promise(resolve => request.signal.addEventListener("abort", resolve));
      case "/api/openings/browse": {
        if (acceptedStartMode) {
          const input = JSON.parse(request.body);
          if (input.moves.join() === acceptedSicilian.join()) {
            return new Promise(resolve => savedStartReads.push({ input, resolve }));
          }
        }
        if (browseHandoff) {
          const { moves } = JSON.parse(request.body);
          const matched = moves[4] === "b1c3" ? 5 : Math.min(moves.length, 4);
          return Response.json({ kind: "page", disclosure_basis: "constant", books: [{
            repertoire: { id: "saved", color: "white", example_line: "Sicilian" }, matched,
            in_book: matched === moves.length, departure_next: ["b1c3"], next: matched === 4 ? ["b1c3"] : [],
            lines: [{ id: "sicilian-example", name: "Saved Sicilian example", moves: [...sicilianEntry, "b1c3"] }],
          }] });
        }
        return Response.json({ kind: "page", disclosure_basis: "constant", books: manualGame
          ? [{ repertoire: { id: "saved", color: "white", example_line: "A repertoire" }, matched: Math.min(8, JSON.parse(request.body).moves.length), departure_next: ["f1d3"], next: [], lines: [] }]
          : [] });
      }
      case "/api/coverage/variants/saved/white": return Response.json({ dataset, variants: [] });
      case "/api/openings/browse/anchor":
        return holdAnchor ? new Promise(resolve => { resolveAnchor = resolve; }) : Response.json({ kind: "branch", start_at: 0 });
      case "/api/openings/browse/conflict": {
        const preview = manualGame ? { kind: "conflict", proposed: "c2c4", witness: { line_id: "caro-kann", revision: 3,
          name: "Caro-Kann", ply: 8, start_at: 0, route: { fen: gameRoute.fen, moves: [...caroMoves.slice(0, 8), "f1d3"] } } }
          : { kind: "conflict", proposed: "e2e4", witness: { line_id: "saved-line", revision: 3,
          name: "Saved line", ply: 0, start_at: 0, route: { fen: gameRoute.fen, moves: ["d2d4"] } } };
        if (holdConflictRead) {
          conflictSignal = request.signal;
          return new Promise(resolve => { releaseConflictRead = () => resolve(Response.json(preview)); });
        }
        return Response.json(preview);
      }
      case "/api/openings/edit/preview":
        return Response.json({ kind: "ready", basis: "a".repeat(64), affected: [] });
      case "/api/openings/edit": {
        if (browseHandoff && url.searchParams.get("card") === nearbySicilian.card) {
          nestedSavedLineReads++;
          return Response.json({ kind: "editable", dataset, id: "similar-sicilian", repertoire_id: "saved", color: "white",
            name: "Similar Sicilian edit", ply: 4, start_at: 0, revision: 1,
            route: { fen: gameRoute.fen, moves: [...sicilianEntry, "b1c3"] } });
        }
        const command = JSON.parse(request.body);
        replacementRequests.push(command);
        if (command.kind === "trim_route") {
          return Response.json({ kind: "route_trimmed", id: "retained-prefix", revision: command.revision + 1,
            archived: false, requeued: 0, repertoire: { id: "saved", color: "white" } });
        }
        if (replacementCase === "lost") throw new TypeError("Reply lost");
        if (replacementCase === "malformed") return Response.json({ code: "stale_opening_edit" }, { status: 502 });
        if (replacementCase === "malformed-body") return Response.json({ code: "stale_opening_edit" }, { status: 409 });
        if (replacementCase === "malformed-status") return Response.json({ code: "stale_opening_edit", error: "Invalid proxy reply." }, { status: 502 });
        if (replacementCase === "accepted") {
          return Response.json({ id: "changed-reply", repertoire: { id: "saved", color: "white" }, requeued: 0, revision: command.revision + 1 });
        }
        if (replacementCase === "wrong-scope-direct" || replacementCase === "wrong-color-direct") {
          const repertoire = replacementCase === "wrong-color-direct" ? { id: "saved", color: "black" } : { id: "foreign", color: "white" };
          return Response.json({ id: "changed-reply", repertoire, requeued: 0, revision: 4 });
        }
        if (replacementCase === "detached") return new Promise(resolve => { resolveReplacement = resolve; });
        if (replacementCase === "direct") return Response.json({ code: "stale_opening_edit", error: "Reply changed." }, { status: 409 });
        return Response.json({ kind: "pending", command: replacementStatus });
      }
      case "/api/openings/edit/status":
        assert.equal(url.searchParams.get("dataset"), "A");
        assert.equal(url.searchParams.get("command"), replacementStatus);
        if (replacementCase === "profile") {
          return Response.json({ kind: "failed", code: "other_opening_dataset", error: "Original profile unavailable." });
        }
        if (replacementCase === "wrong-scope-poll" || replacementCase === "accepted-poll") {
          const id = replacementCase === "accepted-poll" ? "saved" : "foreign";
          return Response.json({ kind: "saved", receipt: { id: "changed-reply", repertoire: { id, color: "white" }, requeued: 0, revision: 4 } });
        }
        return Response.json({ kind: "failed", code: "opening_edit_failed", error: "Replacement failed." });
      case "/api/openings/repertoires": {
        const expected = url.searchParams.get("dataset");
        repertoireReads.push({ expected, active: dataset });
        if (expected && expected !== dataset) return Response.json({ code: "stale_dataset" }, { status: 409 });
        const rows = [{ id: "saved", color: "white", example_line: dataset === "A" ? "A repertoire" : "B repertoire", name_revision: 1 }];
        if (holdAnchor) rows.push({ id: "alternate", color: "white", example_line: "Another A repertoire", name_revision: 1 });
        return Response.json(rows);
      }
      case "/api/openings/repertoires/saved/white/lines": {
        const expected = url.searchParams.get("dataset");
        const after = url.searchParams.get("after");
        const basis = url.searchParams.get("disclosure_basis");
        savedLineReads.push({ expected, after, basis });
        if (heldList && (!heldList.after || heldList.after === after)) { heldList.signal = request.signal; return heldList.promise; }
        if (expected !== dataset) return staleFeedback();
        if (foreignSavedLinePage) return Response.json({ kind: "page", disclosure_basis: savedLineBasis,
          rows: [{ dataset: "B", id: "foreign", name: "Foreign saved line" }] });
        if (changedSavedLinePage) return Response.json({ kind: "changed" });
        if (unavailableSavedLinePage) return Response.json({ code: "bad_gateway",
          error: "Saved lines are temporarily unavailable." }, { status: 502 });
        if (withheldSavedLinePage) return Response.json({ code: "opening_answer_withheld",
          error: "Finish the active Study exercise before viewing or saving these opening moves." }, { status: 409 });
        const start = after ? Number(after.slice("line-".length)) + 1 : 0;
        const rows = Array.from({ length: 100 }, (_, offset) => {
          const number = start + offset;
          return { dataset, id: `line-${number}`, name: `${dataset} saved line ${number}`,
            repertoire_id: "saved", color: "white", start_at: 0, revision: savedLineRevision,
            route: acceptedStartMode ? { fen: gameRoute.fen, moves: [...sicilianEntry, "b1c3"] } : gameRoute };
        });
        return Response.json({ kind: "page", disclosure_basis: savedLineBasis, rows });
      }
      case "/api/openings/repertoires/saved/white": {
        if (request.method === "POST") {
          assert.equal(JSON.parse(request.body).dataset, "A");
          if (switchAfterRename) dataset = "B";
          return Response.json({ status: "saved", name: "Accepted rename", revision: 2 });
        }
        const expected = url.searchParams.get("dataset");
        renameReads.push(expected);
        if (expected !== dataset) return staleFeedback();
        return Response.json({ id: "saved", color: "white", example_line: "Verified current name", name_revision: 2 });
      }
      case "/api/openings/engine-moves": {
        const input = JSON.parse(request.body);
        engineRequests.push(input);
        if (!engineFixture || engineUnavailable) return Response.json({ status: "unavailable" });
        const board = new Chess(input.fen);
        const index = (board.moveNumber() - 3) * 2 + Number(board.turn() === "b");
        const first = suggestedLine[index];
        const roots = board.moves({ verbose: true }).map(move => move.lan);
        assert.ok(roots.includes(first));
        if (!input.scored && !input.move_analysis) return Response.json({ status: "ranked", first_moves: [first] });
        const frame = { status: "evaluated", depth: input.move_analysis ? 20 : 8, lines: [first, ...roots.filter(move => move !== first)]
          .map((first_move, index) => ({ first_move, score: { kind: "centipawns", white: index ? -24 : 118 } })) };
        return input.move_analysis ? new Response(JSON.stringify(frame) + "\n",
          { headers: { "Content-Type": "application/x-ndjson" } }) : Response.json(frame);
      }
      case "/api/openings/explorer": return Response.json({ kind: "needs_token" });
      case "/api/analysis/threat": {
        const input = JSON.parse(request.body);
        threatRequests.push(input);
        return Response.json({ status: "unavailable" });
      }
      case "/api/openings/maia": return Response.json({ kind: "unavailable" });
      case "/api/openings/similar-moves": {
        const input = JSON.parse(request.body);
        similar.push(input);
        if (browseHandoff && input.nearby) {
          return Response.json({ status: "ranked", moves: [],
            current: { card: "d".repeat(64), version: "opening:1:current" }, coverage: { first_move: "b1c3" },
            nearby: [{ target: nearbySicilian, first_move: "b1c3", san: "Nc3", distance: 2,
              example: { fen: input.fen, position_id: "similar-sicilian" } }] });
        }
        return Response.json({ status: "dataset_changed" });
      }
      case "/api/openings/patterns":
        if (request.method === "POST") return Response.json({ status: "preparing" });
        if (url.searchParams.has("pattern")) return Response.json({ dataset: "A", games_state: "ready", study_state: "ready",
          moves: [], examples: [{ source: "games", reference: "pattern-game", ply: 4, played: "Nf6", day: "2026-12-04" }] });
        return Response.json({ dataset: "A", basis: "current", games: { state: "ready", evaluated: 7 },
          study: { state: "ready", evaluated: 2 }, rows: [{ id: "gap", kind: "gap", games: 3, study: 0,
            example_move: "Nf6", move_count: 1, last_seen: "2026-12-04" }] });
      case "/api/games/archive/pattern-game":
        assert.equal(url.searchParams.get("dataset"), "A");
        if (switchAfterPatternGame) dataset = "B";
        return Response.json({ dataset: "A", id: "pattern-game",
          route: engineFixture ? { ...gameRoute, moves: [...gameRoute.moves, "a2a3"] } : gameRoute,
          white: "White", black: "Black", learner_color: "white" });
      case "/api/games/archive/pattern-game/repertoires": {
        const expected = url.searchParams.get("dataset");
        feedbackRequests.push({ operation: "choices", dataset: expected });
        if (expected !== dataset || staleFeedbackRead === "choices") return staleFeedback();
        return Response.json({ game: "pattern-game", learner_color: "white", more: false,
          choices: chooseGameRepertoire ? [{ id: "saved", color: "white", example_line: "A repertoire" }] : [] });
      }
      case "/api/games/archive/pattern-game/opening-review/saved": {
        const expected = url.searchParams.get("dataset");
        feedbackRequests.push({ operation: "opening review", dataset: expected });
        if (expected !== dataset || staleFeedbackRead === "opening review") return staleFeedback();
        return Response.json({ game: "pattern-game", repertoire: "saved", basis: "a".repeat(64), outcome: "departure",
          color: "black", ply: 3, move_number: 2, played: uncoveredMoveLabel, prepared: ["Nc6"] });
      }
      case "/api/games/archive/pattern-game/feedback/saved": {
        if (request.method === "POST") {
          const body = JSON.parse(request.body);
          feedbackRequests.push({ operation: "comparison command", ...body });
          if (body.dataset !== dataset) return staleFeedback();
        } else {
          const expected = url.searchParams.get("dataset");
          feedbackRequests.push({ operation: "comparison read", dataset: expected });
          if (expected !== dataset || staleFeedbackRead === "comparison read") return staleFeedback();
        }
        return Response.json({ game: "pattern-game", repertoire: "saved", learner_color: "white",
          state: "not_compared", current: false, revision: 7, generation: 4, legacy_only: true });
      }
      case "/api/games": return Response.json([], { headers: { "x-tempo-archive-basis": "basis" } });
      case "/api/games/jobs": return Response.json([]);
      case "/api/openings/pgn": {
        const input = JSON.parse(request.body);
        assert.equal(input.variations, true);
        if (branchPgn === "hold") return new Promise(resolve => { releaseBranchPgn = resolve; });
        if (branchPgn) return Response.json(branchPgn);
        return Response.json({ main: { fen: gameRoute.fen, moves: ["e2e4", "e7e5", "g1f3"] },
          variations: [{ fen: gameRoute.fen, moves: ["e2e4", "c7c5", "g1f3"] }] });
      }
      case "/api/openings": {
        const command = JSON.parse(request.body);
        deliveries.push(command);
        if (saveOpeningReply) return saveOpeningReply(command);
        if (command.dataset && command.dataset !== dataset) {
          return Response.json({ code: "other_opening_dataset" }, { status: 409 });
        }
        if (command.request === "a-save") {
          return Response.json({ code: "invalid_opening_edit", error: "Edit this line and try again." }, { status: 400 });
        }
        return Response.json({ id: "accepted-opening", repertoire: { id: command.destination.repertoire_id ?? "new-opening", color: command.color } });
      }
      default: unexpected.push(path); return Response.json({}, { status: 404 });
    }
  });
  const button = label => [...document.querySelectorAll("button")].find(button => (button.textContent === label || button.dataset.san === label));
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
    await act(async () => playBoardMove(window, board, "a2a3"));
    await act(() => new Promise(resolve => setTimeout(resolve, 5)));
  }
  async function openPatternEvidence() {
    await click("Opening Patterns");
    await act(async () => document.querySelector('table[aria-label="Opening pattern results"] button[aria-expanded]').click());
  }
  function openComparison() {
    return act(async () => {
      const comparison = document.querySelector(".game-comparison");
      comparison.open = true;
      comparison.dispatchEvent(new window.Event("toggle", { bubbles: true }));
    });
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
    await click("Analyze position");
    await act(async () => new Promise(resolve => setTimeout(resolve, 160)));
    assert.deepEqual(similar, [{ dataset: "B", fen: "rnbqkbnr/pppppppp/8/8/8/P7/1PPPPPPP/RNBQKBNR b KQkq - 0 1",
      repertoire_id: "saved", color: "white", other_positions: true }]);
    assert.match(document.body.textContent, /profile changed/);
    await selectDestination("new");
    const openingName = bForm.querySelector("input");
    assert.equal(openingName.value, "", "a new repertoire still asks for a name");
    await act(async () => {
      openingName.value = "New repertoire";
      openingName.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    await submit("Save opening");
    assert.equal(document.querySelector("h1").textContent, "Browse openings");
    assert.equal(deliveries.length, 1);
    assert.equal(deliveries[0].dataset, "B");
    assert.equal(deliveries[0].name, "New repertoire");
    assert.deepEqual(deliveries[0].route.moves, ["a2a3"]);
    assert.equal(session.get(legacyKey), JSON.stringify(aDraft));
    assert.equal(local.get(journalKey), JSON.stringify(pending));

    // A local board route can seed Coverage. A saved tape cannot cross either handoff.
    await act(async () => root.unmount());
    browseHandoff = true;
    session.set("tempo-opening-browser", JSON.stringify({ dataset, game: sicilianEntry,
      gamePly: sicilianEntry.length, selected: { id: "saved", color: "white", example_line: "Sicilian" } }));
    await mount();
    async function waitForHandoff(predicate, label) {
      for (let tick = 0; tick < 60 && !predicate(); tick += 1) {
        await act(() => new Promise(resolve => setTimeout(resolve, 10)));
      }
      assert.ok(predicate(), label);
    }
    await waitForHandoff(() => button("Nc3"), "entered route lookup");
    await click("Analyze position");
    await click("Check coverage from here");
    await waitForHandoff(() => button("Scan from board position"), "Coverage receives the entered route");
    assert.match(document.body.textContent, /1\. e4 c5 2\. Nf3 Nc6 · white/);
    await click("Browse");
    await click("Back to game");
    await waitForHandoff(() => button("Nc3"), "saved move lookup");
    assert.equal(button("Saved Sicilian example"), undefined);
    await click("Nc3");
    assert.ok(button("3. Nc3"));
    await click("2… Nc6");
    await waitForHandoff(() => button("Nc3"), "entered route lookup after replay");
    await click("Analyze position");
    await click("Similar positions");
    await waitForHandoff(() => button("Nc3 · Distance 2"), "the mounted nearby-position result");
    await click("Nc3 · Distance 2");
    const picker = [...document.querySelectorAll("summary")].find(node => node.textContent === "Mistake notes").parentNode;
    const open = node => act(async () => {
      node.open = true;
      node.dispatchEvent(new window.Event("toggle"));
    });
    await open(picker);
    await open(picker.querySelector("details"));
    assert.equal(comparisonNoteReads.length, 1);
    await click("Edit similar reply");
    await waitForHandoff(() => button("Back to comparison") && document.querySelector("textarea"), "the addressed edit is open");
    assert.ok(picker.closest("[inert]"));
    assert.ok(comparisonNoteReads[0].aborted, "the editor cancels the covered note read");
    assert.equal(picker.querySelector("details"), null, "the inert picker builds no alternatives");
    assert.equal(comparisonNoteReads.length, 1);
    await click("Back to comparison");
    await waitForHandoff(() => comparisonNoteReads.length === 2, "returning rechecks the selected mistake");
    await waitForHandoff(() => button("Nc3 · Distance 2"), "nearby position is available again");
    await click("Nc3 · Distance 2");
    await click("Edit similar reply");
    assert.ok(comparisonNoteReads[1].aborted);
    holdContext = true;
    libraryHidden = true;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    libraryHidden = false;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    assert.equal(Boolean(button("Back to comparison")), false, "an unverified profile conceals the comparison editor");
    await act(async () => confirmContext());
    holdContext = false;
    await waitForHandoff(() => document.querySelector('[aria-label="Move analysis"]'),
      "same-profile Browse comparison unlocks after the editor scope is withdrawn");
    assert.equal(document.querySelector('[aria-label="Interactive chessboard"]').closest("[inert]"), null);
    browseHandoff = false;
    await act(async () => root.unmount());
    dataset = "A";
    await mount();
    assert.equal(document.querySelector("h1").textContent, "Browse openings");
    await click("Resume line draft");
    assert.equal(document.querySelector("h1").textContent, "Save analysis line");
    assert.ok(button("Retry save") && !button("Retry save").disabled, "only A can retry the exact original save");
    assert.equal(session.has(legacyKey), false, "resuming A migrates its own legacy parked draft");
    assert.deepEqual(JSON.parse(session.get(parkedA)).saveRequest, pending.saveRequest);
    assert.equal(local.get(journalKey), JSON.stringify(pending));
    const priorDeliveries = deliveries.length;
    const peer = new BroadcastChannel("tempo-opening-disclosure");
    try {
      legacyAllowed = false;
      await act(async () => peer.postMessage(null));
      assert.equal(Boolean(button("Undo")), false, "predecessor moves stay concealed during blind Study");
      assert.ok(button("Retry save") && !button("Retry save").disabled);
      assert.equal(local.get(journalKey), JSON.stringify(pending));
      legacyAllowed = true;
      await act(async () => peer.postMessage(null));
      assert.ok(button("Undo"), "legacy draft restored in place");
      assert.equal(deliveries.length, priorDeliveries);
    } finally { peer.close(); }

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

    // Older game drafts could originate from a tactical recommendation.
    // Keep the Save retrievable even while the historical line is concealed.
    const deliveryCount = deliveries.length;
    for (const old of [true, false]) {
      await act(async () => root.unmount());
      const gameDraft = { ...pending, source: "game", continuationId: "game-draft",
        ...(old ? {} : { analysisRef: null }) };
      local.set(journalKey, JSON.stringify(gameDraft));
      session.set(parkedA, JSON.stringify(gameDraft));
      session.set(legacyKey + ":last", "A");
      legacyAllowed = false;
      await mount();
      await click("Resume line draft");
      const retained = () => document.querySelector('[aria-label="Retained library draft"]');
      assert.equal(Boolean(retained()), old, "only an unbound predecessor game draft needs conservative authorization");
      assert.ok(button("Retry save") && !button("Retry save").disabled, "retry the original game command");
      assert.deepEqual(JSON.parse(local.get(journalKey)).saveRequest, pending.saveRequest);
      if (old) {
        const sender = new BroadcastChannel("tempo-opening-disclosure");
        try {
          legacyAllowed = true;
          await act(async () => sender.postMessage(null));
          assert.ok(!retained(), "restore the legacy game draft when allowed");
          legacyAllowed = false;
          await act(async () => sender.postMessage(null));
          assert.ok(retained(), "withdraw the retained game draft on a later peer transition");
        } finally { sender.close(); }
      }
      assert.equal(deliveries.length, deliveryCount);
    }
    legacyAllowed = true;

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
    assert.match(document.body.textContent, /Reply replaced\. Continue on the board/);
    assert.equal(Boolean(button("Resume reply replacement")), false);
    await submit("Save continuation");
    assert.equal(deliveries.at(-1).name, "Edited suffix");
    assert.deepEqual(deliveries.at(-1).route.moves, ["e2e4", "e7e5"]);

    await openPatternEvidence();
    switchAfterPatternGame = true;
    const readsBeforeSwitch = repertoireReads.length;
    const engineBeforeSwitch = engineRequests.length;
    const writesBeforeSwitch = deliveries.length;
    await click("Add line");
    await playA3();
    assert.match(document.body.textContent, /belongs to another Tempo profile/);
    assert.doesNotMatch(document.body.textContent, /[AB] repertoire/);
    assert.equal(repertoireReads.length, readsBeforeSwitch, "foreign Library cannot query destination choices");
    assert.equal(Boolean(button("Find similar moves")), false);
    assert.equal(Boolean(button("Build a line with Stockfish")), false);
    assert.equal(engineRequests.length, engineBeforeSwitch, "a foreign draft cannot query its position");
    assert.equal(button("Add line").disabled, true);
    await act(async () => button("Add line").closest("form").dispatchEvent(new window.Event("submit", { bubbles: true, cancelable: true })));
    assert.equal(deliveries.length, writesBeforeSwitch, "the submit handler fences a foreign profile too");

    dataset = "A";
    switchAfterPatternGame = false;
    await openPatternEvidence();
    await click("Add line");
    assert.deepEqual(repertoireReads.at(-1), { expected: "A", active: "A" });
    await playA3();
    dataset = "B";
    await submit("Add line");
    assert.equal(deliveries.at(-1).dataset, "A", "the endpoint sees the draft address even after Library verified A");
    assert.match(document.body.textContent, /Return to the original Tempo profile/);
    dataset = "A";
    await submit("Retry save");
    assert.equal(deliveries.at(-1).request, deliveries.at(-2).request);
    assert.deepEqual(deliveries.at(-1), { dataset: "A", name: "", color: "white", start_at: 4,
      request: deliveries.at(-2).request, route: { ...gameRoute, moves: [...gameRoute.moves, "a2a3"] },
      destination: { kind: "existing", repertoire_id: "saved" } });

    await openPatternEvidence();
    await click("Replay game");
    assert.equal(document.querySelector("h1").textContent, "Games");
    assert.equal(Boolean(button("Review PGN in Openings before importing")), true);
    assert.deepEqual(feedbackRequests, [
      { operation: "choices", dataset: "A" }, { operation: "opening review", dataset: "A" },
    ]);
    assert.match(document.body.textContent, /Opponent played an uncovered reply/);
    await openComparison();
    assert.match(document.body.textContent, /No saved comparison/);
    assert.doesNotMatch(document.body.textContent, /Earlier mismatch/);
    assert.deepEqual(feedbackRequests.at(-1), { operation: "comparison read", dataset: "A" });
    assert.equal(feedbackRequests.length, 3);
    dataset = "B";
    await click("Compare game");
    assert.deepEqual(feedbackRequests.at(-1), { operation: "comparison command", dataset: "A", revision: 7, generation: 4 });
    assert.equal(feedbackRequests.length, 4, "typed mismatch never refreshes feedback against the new profile");
    assert.match(document.body.textContent, /Tempo profile changed/);
    assert.doesNotMatch(document.body.textContent, /Opponent played an uncovered reply/);
    assert.equal(Boolean(button("Compare game")), false);
    assert.equal(Boolean(button("Add line for Nf6")), false);
    await click("Add line from board position");
    assert.match(document.body.textContent, /belongs to another Tempo profile/, "Games replay keeps the same draft address");

    dataset = "A";
    for (const operation of ["choices", "opening review", "comparison read"]) {
      staleFeedbackRead = operation;
      const before = feedbackRequests.length;
      await openPatternEvidence();
      await click("Replay game");
      if (operation === "comparison read") await openComparison();
      assert.deepEqual(feedbackRequests.at(-1), { operation, dataset: "A" });
      assert.equal(feedbackRequests.length - before, ["choices", "opening review", "comparison read"].indexOf(operation) + 1);
      assert.match(document.body.textContent, /Tempo profile changed/);
      assert.equal(Boolean(button("Compare game")), false);
      assert.equal(Boolean(button("Add line from board position")), true);
      const retired = feedbackRequests.length;
      await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
      assert.equal(feedbackRequests.length, retired, "retired feedback cannot refresh on visibility");
    }

    staleFeedbackRead = undefined;
    engineFixture = true;
    const beforeEngine = engineRequests.length;
    const beforeOpeningSave = deliveries.length;
    await openPatternEvidence();
    await click("Replay game");
    await click("Review uncovered reply");
    assert.equal(engineRequests.length, beforeEngine, "replay and its opening report make no engine request");
    await click("Analyze your move with Stockfish");
    await act(async () => new Promise(resolve => setTimeout(resolve, 160)));
    assert.match(document.body.textContent, /Stockfish is unavailable/);
    const address = new Chess(gameRoute.fen);
    for (const move of gameRoute.moves) address.move(move);
    assert.deepEqual(engineRequests.at(-1), { fen: address.fen(), move_analysis: true });
    engineUnavailable = false;
    await click("Retry Stockfish");
    await act(async () => new Promise(resolve => setTimeout(resolve, 160)));
    const scoredMoves = [...document.querySelectorAll('.analysis-move-row')];
    assert.equal(scoredMoves[0].dataset.san, "Nxe5");
    assert.match(scoredMoves[0].textContent, /1\.18/);
    assert.match(scoredMoves.find(row => row.dataset.san === "a3").textContent, /Played.*-0\.24/);

    const path = new Chess(address.fen());
    const expectedPositions = suggestedLine.map(move => {
      const fen = path.fen();
      path.move(move);
      return { fen };
    });

    chooseGameRepertoire = false;
    await click("Back to game");
    await openPatternEvidence();
    await click("Replay game");
    await click("Add line from board position");
    assert.match(document.body.textContent, /New line from game/);
    assert.equal(button("Save opening").disabled, true, "no repertoire has been selected");
    assert.equal(engineRequests.length, beforeEngine + 2, "opening the draft makes no engine request");
    await click("2. Nf3");
    assert.equal(Boolean(button("Build a line with Stockfish")), false, "Stockfish cannot build before the draft starting position");
    assert.match(document.body.textContent, /Return to the starting position/);
    assert.equal(engineRequests.length, beforeEngine + 2);
    await click("2… Nf6");
    await click("Build a line with Stockfish");
    await click("Preview Stockfish continuation");
    assert.deepEqual(engineRequests.slice(beforeEngine + 2), expectedPositions);
    assert.equal(deliveries.length, beforeOpeningSave, "preview performs no durable write");
    assert.equal(local.has(journalKey), false, "preview performs no journal write");
    await click("Discard line draft");

    chooseGameRepertoire = true;
    uncoveredMoveLabel = "edited move label";
    await openPatternEvidence();
    await click("Replay game");
    await click("Add line for edited move label");
    assert.match(document.body.textContent, /New line after 2\.\.\. edited move label/);
    await playA3();
    assert.equal(button("Add line").disabled, false, "manual authoring remains available");
    await click("Undo");
    await click("Build a line with Stockfish");
    const moveLimit = document.querySelector('input[type="number"]');
    assert.ok(moveLimit);
    assert.equal(Boolean(moveLimit.closest("form")), false, "optional preview validation cannot gate the durable save form");
    await click("Preview Stockfish continuation");
    assert.deepEqual(engineRequests.slice(beforeEngine + 2 + expectedPositions.length), expectedPositions);
    assert.equal(deliveries.length, beforeOpeningSave);
    assert.equal(button("Add line").disabled, true, "preview has not edited the draft");
    await click("Use this continuation");
    assert.match(document.body.textContent, /Line through 8\.\.\.c6/);

    const draftFen = document.querySelector(".openings-board .board-display").dataset.fen;
    await click("Threat (X)");
    await act(() => new Promise(resolve => setTimeout(resolve, 150)));
    assert.deepEqual(threatRequests, [{ fen: draftFen }]);
    assert.ok(button("Retry threat"));
    saveOpeningReply = command => {
      assert.equal(continuationLockHeld, true, "first delivery starts while the dataset journal is locked");
      assert.deepEqual(JSON.parse(local.get(journalKey)).saveRequest, command, "persist before sending");
      return new Response("{", { status: 200, headers: { "content-type": "application/json" } });
    };
    const successNotices = () => (document.body.textContent.match(/Line is in your repertoire/g) ?? []).length;
    const previousSuccesses = successNotices();
    await submit("Add line");
    const gameSave = deliveries.at(-1);
    assert.match(gameSave.request, /^[a-f0-9-]{36}$/);
    assert.deepEqual(gameSave, { dataset: "A", name: "", color: "white", start_at: 4, request: gameSave.request,
      route: { ...gameRoute, moves: [...gameRoute.moves, ...suggestedLine] }, destination: { kind: "existing", repertoire_id: "saved" } });
    assert.match(document.body.textContent, /save could not be confirmed/);
    assert.equal(successNotices(), previousSuccesses, "an incomplete response does not announce acceptance");
    assert.equal(button("Undo").disabled, true);
    assert.equal(button("Discard line draft").disabled, true);
    assert.equal(Boolean(button("Build a line with Stockfish")), false);
    assert.equal(document.querySelector(".openings-board .board-display").dataset.fen, draftFen);
    assert.equal(button("Threat (X)")?.getAttribute("aria-pressed"), "true", "a pending save cannot withdraw the threat");
    assert.ok(button("Retry threat"));
    assert.deepEqual(threatRequests, [{ fen: draftFen }]);
    assert.equal(JSON.parse(local.get(journalKey)).source, "game");
    const retainedGameSave = local.get(journalKey);

    await openPatternEvidence();
    await click("Replay game");
    await click("Add line for edited move label");
    await playA3();
    await submit("Add line");
    assert.match(document.body.textContent, /Resume the retained opening continuation/);
    assert.equal(deliveries.length, beforeOpeningSave + 1, "another draft cannot deliver over the pending save");
    assert.equal(local.get(journalKey), retainedGameSave);

    await act(async () => root.unmount());
    await mount();
    assert.equal(document.querySelector("h1").textContent, "Browse openings");
    await click("Resume line draft");
    saveOpeningReply = () => Response.json({ id: "incomplete-opening" });
    await submit("Retry save");
    assert.deepEqual(deliveries.at(-1), gameSave);
    assert.equal(local.get(journalKey), retainedGameSave, "a receipt without repertoire scope does not settle the save");
    saveOpeningReply = undefined;
    await submit("Retry save");
    assert.deepEqual(deliveries.at(-1), gameSave);
    assert.equal(deliveries.length, beforeOpeningSave + 3);
    assert.equal(local.has(journalKey), false);
    assert.equal(session.has(parkedA), false);
    assert.equal(Boolean(button("Resume line draft")), false);
    assert.equal(Boolean(button("Retry save")), false);

    await openPatternEvidence();
    await click("Replay game");
    await click("Add line for edited move label");
    await playA3();
    saveOpeningReply = () => Response.json({ code: "invalid_opening_save", error: "Correct the authored line." }, { status: 400 });
    await submit("Add line");
    const rejectedSave = deliveries.at(-1);
    assert.deepEqual(rejectedSave.route.moves, [...gameRoute.moves, "a2a3"]);
    assert.equal(JSON.parse(local.get(journalKey)).saveRequest, null);
    assert.match(document.body.textContent, /Correct the authored line/);
    assert.equal(button("Undo").disabled, false);
    await click("Undo");
    engineUnavailable = true;
    await click("Analyze position");
    await act(async () => new Promise(resolve => setTimeout(resolve, 160)));
    assert.match(document.body.textContent, /Stockfish is unavailable/);
    await playA3();
    assert.equal(button("Add line").disabled, false, "engine failure leaves hand-played moves saveable");
    await click("Undo");
    engineUnavailable = false;
    await act(async () => new Promise(resolve => setTimeout(resolve, 160)));
    if (button("Retry Stockfish")) { await click("Retry Stockfish"); await act(async () => new Promise(resolve => setTimeout(resolve, 160))); }
    await act(async () => document.querySelector('[data-san="Nxe5"]').click());
    await click("Browse");
    await click("Resume line draft");
    saveOpeningReply = undefined;
    await submit("Add line");
    assert.notEqual(deliveries.at(-1).request, rejectedSave.request);
    assert.deepEqual(deliveries.at(-1).route.moves, [...gameRoute.moves, "f3e5"]);
    assert.equal(local.has(journalKey), false);
    assert.equal(Boolean(button("Retry save")), false);

    const oldDraft = JSON.parse(retainedGameSave);
    const correctedCommand = { ...oldDraft.saveRequest, request: crypto.randomUUID(), name: "Corrected in the other tab" };
    const correctedDraft = { ...oldDraft, name: correctedCommand.name, saveRequest: correctedCommand };
    await act(async () => retainContinuation(oldDraft));
    await click("Browse");
    await click("Resume line draft");
    let retryDispatchedUnderLock;
    saveOpeningReply = () => {
      retryDispatchedUnderLock = continuationLockHeld;
      return new Promise(resolve => { resolveOpeningSave = resolve; });
    };
    await submit("Retry save");
    assert.deepEqual(deliveries.at(-1), oldDraft.saveRequest);
    assert.equal(retryDispatchedUnderLock, true, "retry starts while the dataset journal is locked");
    await act(async () => {
      // The other tab receives a conclusive rejection and retains its corrected command while this response is pending.
      await settleLineSave(oldDraft.dataset, oldDraft.continuationId, oldDraft.saveRequest.request, false);
      await retainContinuation(correctedDraft);
    });
    assert.deepEqual(JSON.parse(local.get(journalKey)).saveRequest, correctedCommand, "transport does not hold the journal lock");
    await act(async () => resolveOpeningSave(Response.json({}, { status: 502 })));
    const dispatchesBeforeStaleRetry = deliveries.length;
    saveOpeningReply = () => Response.json({}, { status: 502 });
    await submit("Retry save");
    assert.equal(deliveries.length, dispatchesBeforeStaleRetry, "an already-open stale tab does not deliver over the newer command");
    assert.deepEqual(JSON.parse(local.get(journalKey)).saveRequest, correctedCommand);
    assert.match(document.body.textContent, /This save is no longer pending/);
    assert.equal(Boolean(button("Retry save")), false);

    await click("Browse");
    await click("Resume line draft");
    saveOpeningReply = undefined;
    await submit("Retry save");
    assert.deepEqual(deliveries.at(-1), correctedCommand);
    assert.equal(local.has(journalKey), false);
    engineFixture = false;

    async function openLibrary() {
      await click("Openings");
      await click("Repertoires");
    }
    await openLibrary();
    assert.deepEqual(repertoireReads.at(-1), { expected: "A", active: "A" });
    await click("View saved lines");
    assert.deepEqual(savedLineReads, [{ expected: "A", after: null, basis: "" }]);
    assert.match(document.body.textContent, /A saved line 0/);
    await click("Add a line");
    await playA3();
    assert.match(document.body.textContent, /1 continuation plies/);
    await click("Analyze position");
    await act(async () => document.querySelector(".analysis-pgn a").click());
    await act(async () => {
      const textarea = document.querySelector(".analysis-pgn textarea");
      textarea.value = "1. a3 e5 2. e4";
      textarea.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    const exactRenameKey = "tempo-repertoire-rename:A";
    const exactRename = JSON.stringify({ id: "saved", color: "white", command: {
      dataset: "A", request: "f".repeat(32), revision: 1, name: "Pending private book name",
    } });
    await act(async () => {
      local.set(exactRenameKey, exactRename);
      window.dispatchEvent(new window.Event("tempo-repertoire-rename"));
    });
    assert.match(document.body.textContent, /Pending private book name/);
    holdContext = true;
    const readsBeforeRecheck = savedLineReads.length;
    libraryHidden = true;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    libraryHidden = false;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    assert.doesNotMatch(document.body.textContent, /A repertoire|A saved line 0|Pending private book name/,
      "pending profile verification cannot present the old Library catalog");
    assert.equal(savedLineReads.length, readsBeforeRecheck, "unverified context cannot refresh a stale catalog address");
    assert.equal(document.querySelector(".analysis-pgn textarea"), null, "the draft paste is concealed while the profile is unverified");
    assert.match(document.body.textContent, /1 continuation plies/, "the locally entered draft move remains");
    await act(async () => confirmContext(Response.json({ error: "Library profile unavailable." }, { status: 502 })));
    assert.match(document.body.textContent, /Library profile unavailable/);
    assert.doesNotMatch(document.body.textContent, /A repertoire|A saved line 0|Pending private book name/);
    assert.match(document.body.textContent, /1 continuation plies/, "the locally entered draft move remains");
    assert.equal(local.get(exactRenameKey), exactRename, "failed verification preserves the exact command journal");
    await click("Retry profile check");
    await act(async () => confirmContext());
    holdContext = false;
    assert.match(document.body.textContent, /A saved line 0/, "same-profile verification refreshes the authorized lines");
    assert.equal(document.querySelector(".analysis-pgn textarea").value, "1. a3 e5 2. e4", "matching Library authorization restores the Lichess draft");
    assert.deepEqual(savedLineReads.at(-1), { expected: "A", after: null, basis: "" });
    assert.match(document.body.textContent, /Pending private book name/);
    assert.match(document.body.textContent, /1 continuation plies/, "the locally entered draft move remains");
    assert.equal(local.get(exactRenameKey), exactRename);
    await act(async () => {
      local.delete(exactRenameKey);
      window.dispatchEvent(new window.Event("tempo-repertoire-rename"));
    });
    await click("Discard line draft");
    await click("A saved line 0");
    assert.ok(button("Analyze position"), "a disclosed replay is selected");
    heldList = Promise.withResolvers();
    await click("Load more");
    const oldList = heldList;
    const pendingPageCount = savedLineReads.length;
    heldList = null;
    withheldSavedLinePage = true;
    await act(async () => { await selectionAttempt("study/next", {}); });
    assert.equal(Boolean(button("Analyze position")), false, "visible Library closes the saved replay");
    assert.equal(oldList.signal.aborted, true);
    assert.equal(savedLineReads.length, pendingPageCount, "refresh waits for the aborted append");
    await act(async () => oldList.resolve(Response.json({ kind: "page", disclosure_basis: savedLineBasis,
      rows: [{ dataset, id: "stale", name: "Stale saved line" }] })));
    assert.doesNotMatch(document.body.textContent, /A saved line 0|Stale saved line/);
    assert.match(document.body.textContent, /Finish the active Study exercise/);
    withheldSavedLinePage = false;
    const schedule = globalThis.setTimeout;
    // Library and a visible workspace each own a disclosure observation.
    const polls = new Map();
    const cancel = globalThis.clearTimeout;
    const cancellations = t.mock.method(globalThis, "clearTimeout", timer => {
      polls.delete(timer);
      cancel(timer);
    });
    const timers = t.mock.method(globalThis, "setTimeout", (callback, delay, ...args) => {
      const timer = schedule(callback, delay, ...args);
      if (delay === 5000) polls.set(timer, callback);
      return timer;
    });
    async function poll() {
      const pending = [...polls];
      polls.clear();
      for (const [timer, callback] of pending) {
        clearTimeout(timer);
        await callback();
      }
    }
    await act(async () => { await commandAttempt("study/opening-line", {}); });
    await click("A saved line 0");
    await click("Analyze position");
    assert.ok(button("Back to saved line"));
    withheldSavedLinePage = true;
    await act(async () => poll());
    assert.equal(Boolean(button("Back to saved line")), false, "a missed notification cannot leave saved analysis open");
    assert.match(document.body.textContent, /Finish the active Study exercise/);
    withheldSavedLinePage = false;
    await act(async () => poll());
    await click("A saved line 0");
    await click("Analyze position");
    withheldSavedLinePage = true;
    await act(async () => { await selectionAttempt("study/next", {}); });
    assert.equal(Boolean(button("Back to saved line")), false, "Study revokes retained analysis");
    withheldSavedLinePage = false;
    await act(async () => { await commandAttempt("study/opening-line", {}); });
    await click("A saved line 0");
    await click("Load more");
    assert.deepEqual(savedLineReads.at(-1), { expected: "A", after: "line-99", basis: "first disclosure" });
    assert.match(document.body.textContent, /Page 1 of 10/, "the stable basis keeps both loaded pages");
    await act(async () => poll());
    timers.mock.restore();
    cancellations.mock.restore();
    assert.match(document.body.textContent, /Page 1 of 10/, "a periodic authorization check preserves later pages");
    savedLineBasis = "next disclosure";
    await click("Load more");
    assert.deepEqual(savedLineReads.at(-1), { expected: "A", after: "line-199", basis: "first disclosure" });
    assert.doesNotMatch(document.body.textContent, /A saved line 0/, "a safe later page cannot retain a protected first page");
    assert.equal(Boolean(button("Analyze position")), false, "stale appended pages also retire their selected replay");
    assert.match(document.body.textContent, /Saved lines changed/);
    await click("Retry list");
    assert.deepEqual(savedLineReads.at(-1), { expected: "A", after: null, basis: "" });
    assert.match(document.body.textContent, /A saved line 0/);
    await click("A saved line 0");
    changedSavedLinePage = true;
    await click("Load more");
    assert.doesNotMatch(document.body.textContent, /A saved line 0/, "the server can invalidate a stale page set without rows");
    assert.equal(Boolean(button("Analyze position")), false);
    changedSavedLinePage = false;
    await click("Retry list");
    await click("A saved line 0");
    unavailableSavedLinePage = true;
    await click("Load more");
    assert.match(document.body.textContent, /Saved lines are temporarily unavailable/);
    assert.doesNotMatch(document.body.textContent, /A saved line 0/, "a failed authorization read also retires old pages");
    assert.equal(Boolean(button("Analyze position")), false);
    unavailableSavedLinePage = false;
    await click("Retry list");
    await click("A saved line 0");
    withheldSavedLinePage = true;
    await click("Load more");
    assert.deepEqual(savedLineReads.at(-1), { expected: "A", after: "line-99", basis: savedLineBasis });
    assert.match(document.body.textContent, /Finish the active Study exercise/);
    assert.doesNotMatch(document.body.textContent, /A saved line 0/);
    assert.equal(Boolean(button("Load more")), false);
    assert.equal(button("Analyze position"), undefined, "a guarded list denial closes its selected replay");
    assert.equal(button("Edit line"), undefined);
    withheldSavedLinePage = false;
    await click("Retry list");
    assert.deepEqual(savedLineReads.at(-1), { expected: "A", after: null, basis: "" });
    assert.match(document.body.textContent, /A saved line 0/);
    await click("A saved line 0");
    await click("Analyze position");
    assert.ok(button("Back to saved line"), "the authorized saved line is mounted in analysis");
    await act(async () => document.querySelector(".analysis-pgn a").click());
    await act(async () => {
      const textarea = document.querySelector(".analysis-pgn textarea");
      textarea.value = "1. e4 c5 2. Nf3";
      textarea.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    holdContext = true;
    libraryHidden = true;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    assert.equal(document.querySelector(".analysis-pgn textarea"), null);
    libraryHidden = false;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    assert.equal(document.querySelector(".analysis-pgn textarea"), null, "saved analysis must wait for profile and exact line disclosure");
    unavailableSavedLinePage = true;
    await act(async () => confirmContext());
    holdContext = false;
    assert.equal(document.querySelector(".analysis-pgn textarea"), null, "temporary authorization failure conceals the retained draft");
    assert.match(document.body.textContent, /Saved lines are temporarily unavailable/);
    unavailableSavedLinePage = false;
    await click("Retry saved line");
    assert.equal(document.querySelector(".analysis-pgn textarea").value || document.querySelector(".analysis-pgn textarea").defaultValue, "1. e4 c5 2. Nf3",
      "the same authorized saved analysis resumes its Lichess paste");
    browseHandoff = true;
    await click("Similar positions");
    await waitForHandoff(() => button("Nc3 · Distance 2"), "saved-line comparison");
    await click("Nc3 · Distance 2");
    await click("Edit similar reply");
    await waitForHandoff(() => document.querySelector(".opening-nearby .analysis-pgn a"), "nested saved-line editor");
    await act(async () => document.querySelector(".opening-nearby .analysis-pgn a").click());
    await act(async () => {
      const textarea = document.querySelector(".opening-nearby .analysis-pgn textarea");
      textarea.value = "3. Nc3 d6";
      textarea.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    holdContext = true;
    libraryHidden = true;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    const nestedBeforeReturn = nestedSavedLineReads;
    libraryHidden = false;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    assert.equal(document.querySelector("textarea"), null, "the pending outer scope conceals both saved line and nested editor");
    assert.equal(nestedSavedLineReads, nestedBeforeReturn, "the nested editor cannot reauthorize while its outer context is unresolved");
    await act(async () => confirmContext());
    holdContext = false;
    await waitForHandoff(() => document.querySelector(".opening-nearby .analysis-pgn textarea"), "nested saved-line reauthorization");
    const nestedPaste = document.querySelector(".opening-nearby .analysis-pgn textarea");
    assert.equal(nestedPaste.value || nestedPaste.defaultValue, "3. Nc3 d6");
    assert.equal(nestedSavedLineReads, nestedBeforeReturn + 1);
    await click("Back to comparison");
    browseHandoff = false;
    await click("Back to saved line");
    await click("Edit line");
    await act(async () => document.querySelector(".analysis-pgn a").click());
    await act(async () => {
      const textarea = document.querySelector(".analysis-pgn textarea");
      textarea.value = "1. e4 e5 2. Nf3";
      textarea.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    const editPaste = () => {
      const textarea = document.querySelector(".analysis-pgn textarea");
      return textarea?.value || textarea?.defaultValue;
    };
    heldList = Promise.withResolvers();
    await act(async () => { await selectionAttempt("study/next", {}); });
    assert.equal(document.querySelector("textarea"), null, "the draft is private during a Study recheck");
    const recheck = heldList;
    heldList = null;
    await act(async () => recheck.resolve(Response.json({ kind: "page", disclosure_basis: savedLineBasis,
      rows: [{ dataset, id: "line-0", name: "A saved line 0", repertoire_id: "saved",
        color: "white", start_at: 0, revision: savedLineRevision, route: gameRoute }] })));
    assert.equal(editPaste(), "1. e4 e5 2. Nf3",
      "an unrelated Study notification cannot discard a saved-line edit");
    withheldSavedLinePage = true;
    await act(async () => { await selectionAttempt("study/next", {}); });
    assert.equal(document.querySelector("textarea"), null, "a withheld line keeps the edit private");
    assert.match(document.body.textContent, /Finish the active Study exercise/);
    assert.doesNotMatch(document.body.textContent, /A saved line 0/);
    withheldSavedLinePage = false;
    await act(async () => { await commandAttempt("study/opening-line", {}); });
    assert.equal(editPaste(), "1. e4 e5 2. Nf3",
      "the exact draft resumes after settlement");
    libraryHidden = true;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    assert.equal(document.querySelector("textarea"), null, "saved edit is undisclosed while hidden");
    libraryHidden = false;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    assert.equal(document.querySelector(".analysis-pgn textarea").value || document.querySelector(".analysis-pgn textarea").defaultValue, "1. e4 e5 2. Nf3",
      "the same authorized saved edit resumes its Lichess paste");
    libraryHidden = true;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    savedLineRevision++;
    libraryHidden = false;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    assert.equal(document.querySelector("textarea"), null, "revision change cannot disclose retained edit");
    assert.match(document.body.textContent, /saved line changed or is unavailable/);
    await click("Back to saved lines");
    savedLineRevision--;
    await click("Load more");
    for (let page = 0; page < 5; page++) {
      await act(async () => document.querySelector('nav[aria-label="Saved repertoire lines pages"] button:last-child').click());
    }
    await click("A saved line 100");
    await click("Analyze position");
    await act(async () => document.querySelector(".analysis-pgn a").click());
    libraryHidden = true;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    const obsolete = heldList = Promise.withResolvers();
    obsolete.after = "line-99";
    libraryHidden = false;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    assert.ok(obsolete.signal);
    heldList = null;
    libraryHidden = true;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    assert.ok(obsolete.signal.aborted);
    const laterReadStart = savedLineReads.length;
    libraryHidden = false;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    assert.equal(savedLineReads.length, laterReadStart, "retained analysis and list refresh share one slot");
    await act(async () => obsolete.resolve(Response.json({ kind: "changed" })));
    assert.ok(document.querySelector(".analysis-pgn textarea"), "later-page analysis is restored from its exact bounded page");
    assert.deepEqual(savedLineReads.slice(laterReadStart), [
      { expected: "A", after: null, basis: "" },
      { expected: "A", after: "line-99", basis: savedLineBasis },
    ]);
    libraryHidden = true;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    const priorBasis = savedLineBasis;
    savedLineBasis = "changed during later page";
    libraryHidden = false;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    assert.equal(document.querySelector(".analysis-pgn textarea"), null, "changed later-page disclosure refuses retained analysis");
    await click("Back to saved lines");
    savedLineBasis = priorBasis;
    await click("A saved line 0");
    await click("Analyze position");
    await act(async () => document.querySelector(".analysis-pgn a").click());
    libraryHidden = true;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    assert.equal(button("Back to saved line"), undefined, "the selected saved analysis is concealed on hide");
    withheldSavedLinePage = true;
    libraryHidden = false;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    assert.deepEqual(savedLineReads.at(-1), { expected: "A", after: null, basis: "" });
    assert.match(document.body.textContent, /Finish the active Study exercise/);
    assert.equal(button("Back to saved line"), undefined);
    withheldSavedLinePage = false;
    await click("Retry list");
    dataset = "B";
    await click("Load more");
    assert.deepEqual(savedLineReads.at(-1), { expected: "A", after: "line-99", basis: savedLineBasis });
    assert.match(document.body.textContent, /Tempo profile changed/);
    assert.doesNotMatch(document.body.textContent, /[AB] saved line 0/);
    assert.equal(Boolean(button("Retry list")), false);

    dataset = "A";
    await openLibrary();
    await click("View saved lines");
    await click("A saved line 0");
    await click("Analyze position");
    await act(async () => document.querySelector(".analysis-pgn a").click());
    holdContext = true;
    libraryHidden = true;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    libraryHidden = false;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    dataset = "B";
    await act(async () => confirmContext());
    holdContext = false;
    assert.match(document.body.textContent, /Tempo profile changed/);
    assert.equal(document.querySelector(".analysis-pgn"), null, "a retained saved analysis cannot cross profiles");
    assert.equal(button("Back to saved line"), undefined);

    dataset = "A";
    await openLibrary();
    await click("View saved lines");
    assert.match(document.body.textContent, /A repertoire/);
    await click("Add a line");
    await click("Analyze position");
    await click("Paste PGN");
    await act(async () => {
      const textarea = document.querySelector(".analysis-pgn textarea");
      textarea.value = "1. e4";
      textarea.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    holdContext = true;
    libraryHidden = true;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    libraryHidden = false;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    dataset = "B";
    await act(async () => confirmContext());
    holdContext = false;
    assert.match(document.body.textContent, /Tempo profile changed/);
    assert.doesNotMatch(document.body.textContent, /[AB] repertoire|[AB] saved line 0/);
    assert.equal(document.querySelector(".analysis-pgn textarea"), null, "a different profile cannot restore a paste from the previous profile");

    dataset = "A";
    foreignSavedLinePage = true;
    await openLibrary();
    await click("View saved lines");
    assert.match(document.body.textContent, /Tempo profile changed/);
    assert.doesNotMatch(document.body.textContent, /Foreign saved line/);
    foreignSavedLinePage = false;

    const renameKey = "tempo-repertoire-rename:A";
    const rename = { id: "saved", color: "white", command: {
      dataset: "A", request: "a".repeat(32), revision: 1, name: "Accepted rename",
    } };
    dataset = "A";
    local.set(renameKey, JSON.stringify(rename));
    await openLibrary();
    switchAfterRename = true;
    await click("Retry rename");
    assert.deepEqual(renameReads, ["A"]);
    assert.match(document.body.textContent, /Tempo profile changed/);
    assert.equal(local.has(renameKey), false, "accepted rename settles even when its presentation refresh is stale");
    assert.equal(Boolean(button("Retry name refresh")), false);

    dataset = "A";
    switchAfterRename = false;
    local.set(renameKey, JSON.stringify(rename));
    await openLibrary();
    await click("Retry rename");
    assert.deepEqual(renameReads, ["A", "A"]);
    assert.match(document.body.textContent, /Verified current name/);

    const replacementDraft = { ...aDraft, destination: { id: "saved", color: "white", example_line: "A repertoire" },
      possibleReplacement: true };
    async function openReplacementDraft() {
      await act(async () => {
        local.set(journalKey, JSON.stringify(replacementDraft));
        window.dispatchEvent(new window.Event("tempo-opening-continuation"));
      });
      await click("Openings");
      await click("Resume line draft");
    }
    async function openReplacement() {
      await openReplacementDraft();
      await click("Review reply replacement");
      assert.equal(document.querySelector("h1").textContent, "Edit line");
      await click("Preview reply replacement");
      await click("Confirm reply replacement");
    }
    for (const outcome of ["direct", "polled", "detached", "lost"]) {
      replacementCase = outcome;
      const before = replacementRequests.length;
      await openReplacement();
      assert.equal(replacementRequests.length, before + 1);
      const command = replacementRequests.at(-1);
      assert.equal(command.kind, "replace_reply");
      assert.equal(command.dataset, "A");
      if (outcome === "detached") {
        await click("Openings");
        await act(async () => resolveReplacement(Response.json({ code: "stale_opening_edit", error: "Reply changed." }, { status: 409 })));
      } else if (outcome === "lost") {
        assert.deepEqual(JSON.parse(local.get(journalKey)).replacementEntry.command, command);
        assert.match(document.body.textContent, /Reply lost/);
        await click("Return to saved lines");
        replacementCase = "polled";
        await click("Resume reply replacement");
        assert.deepEqual(replacementRequests.at(-1), command, "an uncertain delivery reuses the exact command");
      }
      assert.equal(JSON.parse(local.get(journalKey)).replacementEntry, null, `${outcome} definitive rejection clears the exact continuation command`);
      if (outcome === "direct") {
        await click("Return to saved lines");
        assert.equal(Boolean(button("Resume reply replacement")), false);
      }
    }

    replacementCase = "direct";
    replacementCleanupFails = true;
    await openReplacement();
    assert.match(document.body.textContent, /could not clear the rejected reply replacement/);
    const rejectedCommand = replacementRequests.at(-1);
    assert.deepEqual(JSON.parse(local.get(journalKey)).replacementEntry.command, rejectedCommand);
    replacementCleanupFails = false;
    await click("Return to saved lines");
    await click("Resume reply replacement");
    assert.deepEqual(replacementRequests.at(-1), rejectedCommand);
    assert.equal(JSON.parse(local.get(journalKey)).replacementEntry, null);

    replacementCase = "profile";
    await openReplacement();
    const mismatchedCommand = replacementRequests.at(-1);
    assert.deepEqual(JSON.parse(local.get(journalKey)).replacementEntry.command, mismatchedCommand);
    assert.deepEqual(JSON.parse(local.get("tempo-line-edit:A")).command, mismatchedCommand);

    local.delete("tempo-line-edit:A");
    local.delete("tempo-line-edit-status:A");
    const lateDraft = { ...aDraft, continuationId: "late-save", destination: { id: "saved", color: "white", example_line: "A repertoire" } };
    local.set(journalKey, JSON.stringify(lateDraft));
    await click("Openings");
    await click("Resume line draft");
    const ambiguous = [
      () => Response.json({}),
      () => Response.json({ id: "line", repertoire: { id: "saved", color: "black" } }),
      () => Response.json({ id: "line", repertoire: { id: "other", color: "white" } }),
      () => Response.json({}, { status: 409 }),
      () => new Response("missing JSON", { status: 422 }),
      () => Response.json({ code: "opening_reply_conflict" }, { status: 409 }),
      () => Response.json({ code: "opening_reply_conflict", error: "Conflict.", replies: { saved: 123 } }, { status: 409 }),
      () => Response.json({ code: "invalid_opening_edit", error: 123 }, { status: 400 }),
      () => Response.json({ code: "invalid_opening_save" }, { status: 400 }),
      () => Response.json({ code: "invalid_opening_save", error: "Incomplete service reply." }, { status: 502 }),
      () => Response.json({ code: "view_unavailable", error: "Could not check the save receipt yet." }, { status: 503 }),
      () => Response.json({ code: "unexpected_problem", error: "Unknown rejection." }, { status: 422 }),
      () => Response.json({ code: "other_opening_dataset", error: "Return to original profile." }, { status: 409 }),
      () => { throw new TypeError("Save response lost"); },
    ];
    let lateCommand;
    for (const reply of ambiguous) {
      saveOpeningReply = reply;
      await submit(lateCommand ? "Retry save" : "Add line");
      lateCommand ??= deliveries.at(-1);
      assert.deepEqual(deliveries.at(-1), lateCommand);
      assert.deepEqual(JSON.parse(local.get(journalKey) ?? "null")?.saveRequest, lateCommand, "ambiguous response retains the exact browser add");
      assert.equal(document.querySelector("h1").textContent, "Save analysis line");
      assert.equal(Boolean(button("Retry save")), true);
    }

    saveOpeningReply = () => new Promise(resolve => { resolveOpeningSave = resolve; });
    await submit("Retry save");
    assert.deepEqual(deliveries.at(-1), lateCommand);
    await openPatternEvidence();
    const newerDraft = { ...lateDraft, name: "Newer parked line",
      saveRequest: { ...lateCommand, request: "newer-request", name: "Newer parked line" } };
    session.set(parkedA, JSON.stringify(newerDraft));
    await act(async () => resolveOpeningSave(Response.json({ id: "late-accepted", repertoire: { id: "saved", color: "white" } })));
    assert.equal(local.has(journalKey), false, "detached acceptance settles the exact durable command");
    assert.equal(document.querySelector("h1").textContent, "Opening Patterns", "detached acceptance cannot navigate");
    assert.equal(session.get(parkedA), JSON.stringify(newerDraft), "a newer parked request for the same continuation survives");

    await click("Repertoires");
    await click("Create a line");
    await playA3();
    await submit("Save opening");
    assert.equal(deliveries.at(-1).request, lateCommand.request, "a new line cannot overwrite a newer parked save");
    assert.match(document.body.textContent, /Resume or discard the retained opening continuation/);
    await click("Browse");
    await click("Resume line draft");
    assert.equal(document.querySelector("h1").textContent, "Save analysis line", "blocked ordinary save cannot clear a newer draft view");
    assert.equal(Boolean(button("Retry save")), true);
    assert.equal(JSON.parse(session.get(parkedA)).saveRequest.request, "newer-request");

    await click("Play vs computer");
    await click("Use a saved opening");
    assert.equal(document.querySelector("h1").textContent, "Openings", "choosing a saved opening does not reopen the parked editor");
    assert.ok(button("View saved lines"));
    await click("Browse");
    await click("Resume line draft");
    assert.ok(button("Retry save"));
    assert.equal(JSON.parse(session.get(parkedA)).saveRequest.request, "newer-request");

    const beforeDetachedPrepare = deliveries.length;
    const unsubmitted = { ...lateDraft, continuationId: "detach-before-delivery" };
    local.set(journalKey, JSON.stringify(unsubmitted));
    holdAnchor = true;
    await click("Openings");
    await click("Resume line draft");
    await act(async () => {
      const select = button("Add line").closest("form").querySelector("select");
      select.querySelector('option[value="alternate/white"]').selected = true;
      select.dispatchEvent(new window.Event("change", { bubbles: true }));
    });
    await submit("Add line");
    await openPatternEvidence();
    holdAnchor = false;
    await act(async () => resolveAnchor(Response.json({ kind: "branch", start_at: 0 })));
    assert.equal(deliveries.length, beforeDetachedPrepare, "a detached anchor read cannot start delivery");
    assert.equal(JSON.parse(local.get(journalKey)).saveRequest, undefined);
    assert.equal(document.querySelector("h1").textContent, "Opening Patterns");

    await click("Openings");
    await click("Resume line draft");
    holdContinuationWrite = true;
    await submit("Add line");
    await openPatternEvidence();
    holdContinuationWrite = false;
    await act(async () => releaseContinuationWrite());
    assert.equal(deliveries.length, beforeDetachedPrepare, "detached retention leaves delivery for explicit recovery");
    assert.equal(document.querySelector("h1").textContent, "Opening Patterns");
    const detachedRequest = JSON.parse(local.get(journalKey)).saveRequest;
    assert.equal(typeof detachedRequest.request, "string");
    await click("Openings");
    await click("Resume line draft");
    saveOpeningReply = null;
    await submit("Retry save");
    assert.deepEqual(deliveries.at(-1), detachedRequest);

    async function holdBrowserRetry(continuationId) {
      await act(async () => {
        local.set(journalKey, JSON.stringify({ ...lateDraft, continuationId }));
        window.dispatchEvent(new window.Event("tempo-opening-continuation"));
      });
      await click("Openings");
      await click("Resume line draft");
      saveOpeningReply = () => Response.json({}, { status: 502 });
      await submit("Add line");
      const expected = deliveries.at(-1);
      saveOpeningReply = () => new Promise(resolve => { resolveOpeningSave = resolve; });
      await submit("Retry save");
      assert.deepEqual(deliveries.at(-1), expected);
    }
    const confirmed = { id: "accepted-retry", repertoire: { id: "saved", color: "white" } };

    await holdBrowserRetry("paused-in-saved-lines");
    await click("View saved lines");
    assert.equal(document.querySelector("h3").textContent, "Saved lines");
    await act(async () => resolveOpeningSave(Response.json(confirmed)));
    assert.equal(local.has(journalKey), false);
    assert.equal(document.querySelector("h1").textContent, "Openings", "a paused draft cannot redirect Library");
    assert.equal(document.querySelector("h3").textContent, "Saved lines", "the selected repertoire remains open");
    assert.equal(Boolean(button("Resume line draft")), false);

    await holdBrowserRetry("paused-then-resumed");
    await click("View saved lines");
    await click("Resume line draft");
    await act(async () => resolveOpeningSave(Response.json(confirmed)));
    assert.equal(document.querySelector("h1").textContent, "Openings", "returning to the draft does not regain its original presentation");
    assert.equal(document.querySelector("h3").textContent, "Saved lines");
    assert.equal(Boolean(button("Retry save")), false);
    assert.equal(Boolean(button("Add line")), false);

    for (const accepted of [true, false]) {
      await holdBrowserRetry(accepted ? "reopened-accepted" : "reopened-rejected");
      await click("Browse");
      await click("Resume line draft");
      assert.ok(button("Retry save"), "the reopened editor initially holds the same unresolved command");
      await act(async () => resolveOpeningSave(accepted ? Response.json(confirmed) :
        Response.json({ code: "invalid_opening_edit", error: "Change this line." }, { status: 400 })));
      assert.equal(Boolean(button("Retry save")), false, "matching settlement retires the reopened editor's pending controls");
      if (accepted) {
        assert.equal(local.has(journalKey), false);
        assert.equal(document.querySelector("h1").textContent, "Openings");
        assert.equal(Boolean(button("Add line")), false, "an accepted browser command cannot become an ordinary add");
      } else {
        assert.equal(JSON.parse(local.get(journalKey)).saveRequest, null);
        assert.equal(document.querySelector("h1").textContent, "Save analysis line");
        assert.equal(button("Undo").disabled, false);
        assert.equal(button("Add line").disabled, false);
        assert.match(document.body.textContent, /Change this line/);
      }
    }

    replacementCase = "accepted";
    for (const lock of ["continuation", "primary"]) {
      const before = replacementRequests.length;
      holdContinuationWrite = lock === "continuation";
      holdLineEditWrite = lock === "primary";
      await openReplacement();
      assert.equal(replacementRequests.length, before, "the held lock precedes delivery");
      await openPatternEvidence();
      await click("Add line");
      assert.match(document.body.textContent, /New line after Nf6/);
      holdContinuationWrite = false;
      holdLineEditWrite = false;
      await act(async () => lock === "continuation" ? releaseContinuationWrite() : releaseLineEditWrite());
      assert.equal(replacementRequests.length, before, `${lock} lock released after detachment cannot dispatch replacement`);
      assert.match(document.body.textContent, /New line after Nf6/, "the new ordinary draft survives the old retention");
      assert.equal(document.querySelector("h1").textContent, "Openings");
      const exact = JSON.parse(local.get(journalKey)).replacementEntry.command;
      assert.equal(exact.kind, "replace_reply");
      await click("Openings");
      await click("Resume line draft");
      await click("Resume reply replacement");
      assert.deepEqual(replacementRequests.at(-1), exact);
      assert.equal(replacementRequests.length, before + 1);
      assert.match(document.body.textContent, /Reply replaced/);
    }
    await openReplacement();
    assert.match(document.body.textContent, /Reply replaced/, "an active confirmation still completes normally");

    replacementCase = "detached";
    await openReplacement();
    await openPatternEvidence();
    await click("Add line");
    await act(async () => resolveReplacement(Response.json({ id: "detached-reply", repertoire: { id: "saved", color: "white" }, requeued: 0, revision: 4 })));
    const acceptedReplacement = JSON.parse(local.get(journalKey));
    assert.equal(acceptedReplacement.replacementEntry, null, "an observed detached acceptance settles the continuation");
    assert.equal(acceptedReplacement.replacementSaved, true);
    assert.match(document.body.textContent, /New line after Nf6/, "detached acceptance must leave the newer draft visible");

    replacementCase = "malformed";
    await openReplacement();
    const exactMalformed = replacementRequests.at(-1);
    assert.deepEqual(JSON.parse(local.get(journalKey))?.replacementEntry?.command, exactMalformed, "malformed direct reply retains the continuation");
    assert.deepEqual(JSON.parse(local.get("tempo-line-edit:A") ?? "null")?.command, exactMalformed, "malformed direct reply retains the primary journal");
    for (const malformed of ["malformed-body", "malformed-status"]) {
      replacementCase = malformed;
      await click("Retry save");
      assert.deepEqual(replacementRequests.at(-1), exactMalformed);
      assert.deepEqual(JSON.parse(local.get(journalKey)).replacementEntry.command, exactMalformed);
      assert.deepEqual(JSON.parse(local.get("tempo-line-edit:A")).command, exactMalformed);
    }
    replacementCase = "direct";
    await click("Retry save");
    assert.deepEqual(replacementRequests.at(-1), exactMalformed);
    assert.equal(JSON.parse(local.get(journalKey)).replacementEntry, null, "typed 409 settles the exact retry");

    await openReplacementDraft();
    holdConflictRead = true;
    await click("Review reply replacement");
    assert.equal(button("Add line").disabled, false, "manual Save remains available during the optional preview");
    await click("View saved lines");
    holdConflictRead = false;
    await act(async () => releaseConflictRead());
    assert.equal(document.querySelector("h1").textContent, "Save analysis line", "late preview cannot open Edit line from the shelf");
    assert.equal(document.querySelector("h3").textContent, "Saved lines");
    assert.equal(conflictSignal.aborted, true, "shelf navigation cancels the disposable preview");

    await openReplacementDraft();
    saveOpeningReply = () => Response.json({ code: "opening_answer_withheld",
      error: "Finish the active Study exercise before viewing or saving these opening moves." }, { status: 409 });
    await submit("Add line");
    assert.equal(JSON.parse(local.get(journalKey)).saveRequest, null, "withheld fresh Save is a definite non-acceptance");
    assert.match(document.body.textContent, /Finish the active Study exercise/);
    assert.equal(button("Add line").disabled, false, "the draft remains available");

    await openReplacementDraft();
    holdConflictRead = true;
    saveOpeningReply = () => Response.json({ code: "opening_reply_conflict", error: "Reply conflict.",
      replies: { saved: "d4", proposed: "e4" } }, { status: 409 });
    await submit("Add line");
    assert.equal(JSON.parse(local.get(journalKey)).saveRequest, null, "definite add rejection settles before optional preview");
    assert.equal(button("Add line").disabled, false, "post-rejection preview leaves manual Save available");
    await click("View saved lines");
    holdConflictRead = false;
    await act(async () => releaseConflictRead());
    assert.equal(conflictSignal.aborted, true, "shelf navigation cancels the post-rejection preview");
    assert.equal(document.querySelector("h3").textContent, "Saved lines");
    await click("Resume line draft");
    await click("Review reply replacement");
    assert.equal(document.querySelector("h1").textContent, "Edit line", "the current presentation can request a fresh preview");

    for (const accepted of [true, false]) {
      replacementCase = "detached";
      await openReplacement();
      await click("Browse");
      await click("Resume line draft");
      assert.ok(button("Resume reply replacement"), "the reopened draft initially shows the exact pending replacement");
      assert.equal(button("Add line").disabled, true);
      await act(async () => resolveReplacement(accepted
        ? Response.json({ id: "late-replacement", repertoire: { id: "saved", color: "white" }, requeued: 0, revision: 4 })
        : Response.json({ code: "stale_opening_edit", error: "Reply changed while this was open." }, { status: 409 })));
      assert.equal(JSON.parse(local.get(journalKey)).replacementEntry, null);
      assert.equal(Boolean(button("Resume reply replacement")), false, "the reopened draft retires controls for the exact terminal replacement");
      assert.equal(document.querySelector("h1").textContent, "Save analysis line");
      const parked = JSON.parse(session.get(parkedA));
      assert.equal(parked.replacementEntry, null);
      assert.equal(Boolean(parked.replacementSaved), accepted);
      assert.equal(button(accepted ? "Save continuation" : "Add line").disabled, false);
      assert.match(document.body.textContent, accepted ? /Reply replaced/ : /Reply changed while this was open/);
    }

    replacementCase = "detached";
    await openReplacement();
    const priorReplacement = JSON.parse(local.get(journalKey));
    await click("Browse");
    const newerReplacement = { ...priorReplacement.replacementEntry,
      command: { ...priorReplacement.replacementEntry.command, request: "cccccccc-cccc-4ccc-8ccc-cccccccccccc" } };
    await act(async () => {
      local.set(journalKey, JSON.stringify({ ...priorReplacement, replacementEntry: newerReplacement }));
      window.dispatchEvent(new window.Event("tempo-opening-continuation"));
    });
    await click("Resume line draft");
    await act(async () => resolveReplacement(Response.json({ id: "prior-replacement", repertoire: { id: "saved", color: "white" }, requeued: 0, revision: 4 })));
    assert.deepEqual(JSON.parse(local.get(journalKey)).replacementEntry, newerReplacement, "a receipt cannot settle a different retained replacement");
    assert.deepEqual(JSON.parse(session.get(parkedA)).replacementEntry, newerReplacement, "a receipt cannot settle a different parked replacement");
    assert.equal(Boolean(button("Resume reply replacement")), true);

    replacementCase = "wrong-scope-direct";
    await openReplacement();
    const directScopeCommand = replacementRequests.at(-1);
    assert.equal(Object.hasOwn(directScopeCommand, "expectedRepertoire"), false, "receipt scope never changes the native command fingerprint");
    assert.deepEqual(JSON.parse(local.get(journalKey)).replacementEntry?.command, directScopeCommand, "wrong-scope direct receipt keeps exact continuation");
    assert.deepEqual(JSON.parse(local.get("tempo-line-edit:A") ?? "null")?.expectedRepertoire, { id: "saved", color: "white" });
    assert.match(document.body.textContent, /Save confirmation was incomplete/);
    replacementCase = "wrong-color-direct";
    await click("Retry save");
    assert.deepEqual(replacementRequests.at(-1), directScopeCommand);
    assert.deepEqual(JSON.parse(local.get(journalKey)).replacementEntry?.command, directScopeCommand, "a same-ID wrong-color receipt is not accepted");
    replacementCase = "accepted";
    await click("Retry save");
    assert.deepEqual(replacementRequests.at(-1), directScopeCommand);
    assert.equal(JSON.parse(local.get(journalKey)).replacementSaved, true);

    replacementCase = "wrong-scope-poll";
    await openReplacement();
    const pollScopeCommand = replacementRequests.at(-1);
    assert.deepEqual(JSON.parse(local.get(journalKey)).replacementEntry?.command, pollScopeCommand, "wrong-scope polled receipt keeps exact continuation");
    assert.deepEqual(JSON.parse(local.get("tempo-line-edit:A") ?? "null")?.expectedRepertoire, { id: "saved", color: "white" });
    assert.match(document.body.textContent, /Could not check this save yet/);
    replacementCase = "accepted-poll";
    const sentBeforeRecovery = replacementRequests.length;
    await click("Return to saved lines");
    assert.equal(replacementRequests.length, sentBeforeRecovery, "a matching polled receipt resolves without another delivery");
    assert.equal(JSON.parse(local.get(journalKey)).replacementEntry, null);
    assert.equal(JSON.parse(local.get(journalKey)).replacementSaved, true);

    async function openInvalidAdd(draft) {
      await act(async () => {
        local.set(journalKey, JSON.stringify(draft));
        window.dispatchEvent(new window.Event("tempo-opening-continuation"));
      });
      await click("Openings");
      await click("Resume line draft");
    }
    function changeAddField(label, value) {
      return act(async () => {
        const control = [...document.querySelectorAll("form label")].find(element => element.textContent.startsWith(label)).querySelector("select");
        assert.equal(control.disabled, false, label);
        control.querySelector(`option[value="${value}"]`).selected = true;
        control.dispatchEvent(new window.Event("change", { bubbles: true }));
      });
    }
    function acceptAdd(command) {
      return Response.json({ id: "corrected-opening", repertoire: { id: command.destination.repertoire_id ?? "corrected-repertoire", color: command.color } });
    }
    await openInvalidAdd({ ...aDraft, continuationId: "invalid-practice-color" });
    await changeAddField("Practice color", "black");
    saveOpeningReply = command => command.color === "black"
      ? Response.json({ code: "invalid_opening_save", error: "This line has no new moves for Black." }, { status: 400 })
      : acceptAdd(command);
    await submit("Save opening");
    const invalidColor = deliveries.at(-1);
    assert.equal(invalidColor.color, "black");
    assert.equal(JSON.parse(local.get(journalKey)).saveRequest, null, "typed wrong color releases the rejected request");
    assert.deepEqual(JSON.parse(local.get(journalKey)).moves, ["e2e4"]);
    assert.match(document.body.textContent, /no new moves for Black/);
    assert.equal(Boolean(button("Retry save")), false);
    await changeAddField("Practice color", "white");
    await submit("Save opening");
    assert.notEqual(deliveries.at(-1).request, invalidColor.request);
    assert.equal(deliveries.at(-1).color, "white");
    assert.deepEqual(deliveries.at(-1).route, invalidColor.route);
    assert.equal(local.has(journalKey), false);

    await openInvalidAdd({ ...aDraft, continuationId: "deleted-destination",
      destination: { id: "deleted", color: "white", example_line: "Deleted A repertoire" } });
    saveOpeningReply = command => command.destination.repertoire_id === "deleted"
      ? Response.json({ code: "invalid_opening_save", error: "The destination repertoire no longer exists." }, { status: 400 })
      : acceptAdd(command);
    await submit("Add line");
    const deletedDestination = deliveries.at(-1);
    assert.deepEqual(deletedDestination.destination, { kind: "existing", repertoire_id: "deleted" });
    assert.equal(JSON.parse(local.get(journalKey)).saveRequest, null, "typed deleted destination releases the rejected request");
    assert.deepEqual(JSON.parse(local.get(journalKey)).moves, ["e2e4"]);
    assert.match(document.body.textContent, /destination repertoire no longer exists/);
    assert.equal(Boolean(button("Retry save")), false);
    await changeAddField("Repertoire", "saved/white");
    await submit("Add line");
    assert.notEqual(deliveries.at(-1).request, deletedDestination.request);
    assert.deepEqual(deliveries.at(-1).destination, { kind: "existing", repertoire_id: "saved" });
    assert.deepEqual(deliveries.at(-1).route, deletedDestination.route);
    assert.equal(local.has(journalKey), false);

    await click("Repertoires");
    manualGame = true;
    session.set("tempo-opening-browser", JSON.stringify({ dataset: "A", game: caroMoves, gamePly: caroMoves.length,
      selected: { id: "saved", color: "white", example_line: "A repertoire" } }));
    await click("Browse");
    for (let tick = 0; tick < 50 && !button("Review your missed move"); tick += 1) {
      await act(() => new Promise(resolve => setTimeout(resolve, 10)));
    }
    await click("Review your missed move");
    assert.match(document.body.textContent, /return to the game to check the full played line against this repertoire/);
    await click("Back to game");
    await click("1. e4");
    for (let tick = 0; tick < 50 && !button("Review your missed move"); tick += 1) {
      await act(() => new Promise(resolve => setTimeout(resolve, 10)));
    }
    assert.equal(button("Replace Bd3 with c4"), undefined, "rewind hides future edits");
    await click("6. Nc3");
    await waitForHandoff(() => button("Replace Bd3 with c4"), "return to the draft");
    const beforePlayedLine = replacementRequests.length;
    await click("Replace Bd3 with c4");
    const parkedLine = session.get(parkedA);
    assert.ok(parkedLine, "Add played line opens a draft after returning to the end");
    const playedLine = JSON.parse(parkedLine);
    assert.deepEqual(playedLine.moves, caroMoves, "Add played line retains every move at the current cursor");
    assert.equal(playedLine.start_at, 8);
    assert.equal(playedLine.destination.id, "saved");
    assert.equal(playedLine.dataset, "A");
    assert.equal(playedLine.possibleReplacement, true);
    await click("Review reply replacement");
    assert.equal(document.querySelector("h1").textContent, "Edit line");
    assert.equal(button("Preview reply replacement").disabled, false);
    assert.equal(replacementRequests.length, beforePlayedLine, "opening the replacement preview doesn't confirm it");

    // Direct Library acceptance hands Browse a saved route that needs fresh disclosure.
    manualGame = false;
    acceptedStartMode = true;
    replacementCase = "accepted";
    await openLibrary();
    await click("View saved lines");
    await click("Edit line");
    await click("2… Nc6");
    await click("Show all legal moves");
    await click("c3");
    await click("Use c3 in this edit");
    await click("Preview reply replacement");
    await click("Save changes");
    assert.ok(button("Continue from the saved reply"));
    session.set("tempo-opening-browser", JSON.stringify({ dataset: "A", game: ["a2a3"], gamePly: 1 }));
    savedStartSources.length = 0;
    await click("Continue from the saved reply");
    await waitForHandoff(() => savedStartReads.length === 1, "the full saved route is addressed for disclosure");
    assert.deepEqual(savedStartReads[0].input, { dataset: "A", moves: acceptedSicilian, projection: "position", book: { id: "saved", color: "white" } });
    const assertUnopened = () => {
      assert.equal(Boolean(button("3. c3")), false, "the accepted reply needs current disclosure before playback");
      assert.ok(button("1. a3"), "the entered board remains available");
      assert.equal(document.querySelector('a[href*="lichess.org/analysis"]'), null, "no saved route can be exported");
      assert.deepEqual(savedStartSources, [], "pending saved content cannot start optional analysis");
    };
    assertUnopened();
    assert.match(document.body.textContent, /Checking the saved reply/);
    const startPage = (reply = {}) => Response.json({
      kind: "page", disclosure_basis: "saved-reply-scope", replies_withheld: false,
      books: [{ repertoire: { id: "saved", color: "white", example_line: "Sicilian" },
        matched: acceptedSicilian.length, next: [], lines: [] }], ...reply,
    });
    await act(async () => savedStartReads[0].resolve(startPage({ replies_withheld: true })));
    assert.match(document.body.textContent, /hidden during your active Study exercise/);
    assertUnopened();
    await click("Retry saved reply");
    await waitForHandoff(() => savedStartReads.length === 2, "retry the saved reply");
    await act(async () => savedStartReads[1].resolve(Response.json({ error: "Book unavailable" }, { status: 502 })));
    assert.match(document.body.textContent, /The saved reply could not be verified/);
    assertUnopened();
    await click("Retry saved reply");
    await waitForHandoff(() => savedStartReads.length === 3, "retry after an unavailable read");
    await act(async () => savedStartReads[2].resolve(startPage({ books: [
      { repertoire: { id: "other", color: "white", example_line: "Other repertoire" },
        matched: acceptedSicilian.length, next: [], lines: [] },
    ] })));
    assertUnopened();
    assert.doesNotMatch(document.body.textContent, /Other repertoire/);
    await click("Retry saved reply");
    await waitForHandoff(() => savedStartReads.length === 4, "retry after a mismatched addressed book");
    await act(async () => savedStartReads[3].resolve(startPage({ books: [
      { repertoire: { id: "saved", color: "white", example_line: "Sicilian" },
        matched: sicilianEntry.length, next: [], lines: [] },
    ] })));
    assertUnopened();
    await click("Retry saved reply");
    await waitForHandoff(() => savedStartReads.length === 5, "retry after a partial route match");
    await act(async () => savedStartReads[4].resolve(startPage()));
    assert.ok(button("3. c3"), "a fully authorized accepted reply opens seamlessly");
    assert.ok(document.querySelector('a[href*="lichess.org/analysis"]'));
    await waitForHandoff(() => savedStartSources.length >= 5, "authorized analysis sources start");
    assert.equal(savedStartReads.length, 5, "the authorized projection serves the opened route without a duplicate lookup");
    await click("Back to game");
    assert.ok(button("1. a3"));

    const nameField = () => button("Add line").closest("form").querySelector("input");
    const analysisDraft = { ...lateDraft, name: "", start_at: 8, moves: caroMoves };
    await act(async () => {
      local.set(journalKey, JSON.stringify({ ...analysisDraft, continuationId: "san-name" }));
      window.dispatchEvent(new window.Event("tempo-opening-continuation"));
    });
    await click("Resume line draft");
    const fullName = "1.e4 c6 2.d4 d5 3.exd5 cxd5 4.Nf3 Nc6 5.c4 Nf6 6.Nc3";
    assert.equal(nameField().value, fullName);
    await click("Undo");
    const shortenedName = fullName.replace(" 6.Nc3", "");
    assert.equal(nameField().value, shortenedName);
    saveOpeningReply = () => Response.json({}, { status: 502 });
    await submit("Add line");
    const sanRequest = deliveries.at(-1);
    assert.equal(sanRequest.name, shortenedName);
    saveOpeningReply = undefined;
    await submit("Retry save");
    assert.deepEqual(deliveries.at(-1), sanRequest);

    const repeatedMoves = ["g1f3", "g8f6", "f3g1", "f6g8"];
    const longDraft = { ...analysisDraft, continuationId: "long-san-name",
      moves: Array.from({ length: 10 }, () => repeatedMoves).flat() };
    await act(async () => {
      local.set(journalKey, JSON.stringify(longDraft));
      window.dispatchEvent(new window.Event("tempo-opening-continuation"));
    });
    await click("Resume line draft");
    const longName = nameField().value;
    assert.ok(longName.length <= 160);
    const uncutName = Array.from({ length: 20 }, (_, index) =>
      `${index + 1}.${index % 2 ? "Ng1 Ng8" : "Nf3 Nf6"}`).join(" ");
    assert.ok(uncutName.startsWith(longName.slice(0, -1)));
    assert.match(longName, / …$/);
    await act(async () => {
      const input = nameField();
      input.value = "My analysis";
      input.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    await click("Undo");
    assert.equal(nameField().value, "My analysis");
    await click("Browse");
    await click("Resume line draft");
    assert.equal(nameField().value, "My analysis");
    await submit("Add line");
    assert.equal(deliveries.at(-1).name, "My analysis");
    await openLibrary();
    await click("View saved lines");
    await click("A saved line 0");
    await click("Analyze position");
    await click("Add analysis line to repertoire");
    const savedPeer = new BroadcastChannel("tempo-opening-disclosure");
    try {
      const priorName = nameField().value;
      assert.ok(priorName.includes("Nf3"));
      const before = deliveries.length;
      legacyAllowed = false;
      withheldSavedLinePage = true;
      savedLineBasis = "protected saved line";
      await act(async () => savedPeer.postMessage(null));
      assert.equal(Boolean(button("Undo")), false, "server analysis cannot become an independent draft");
      assert.equal(Boolean(button("Add line")), false);
      assert.ok(session.has(parkedA), "draft is retained during concealment");
      withheldSavedLinePage = false;
      savedLineBasis = "unrelated blind exercise";
      await act(async () => savedPeer.postMessage(null));
      assert.equal(nameField().value, priorName, "a fresh addressed line is sufficient under unrelated protection");
      assert.equal(deliveries.length, before);
      legacyAllowed = true;
    } finally { savedPeer.close(); }
    await click("Back to analysis");
    await openLibrary();
    await click("View saved lines");
    await click("A saved line 0");
    await click("Analyze position");
    await click("Paste PGN");
    await act(async () => {
      const input = document.querySelector(".analysis-pgn textarea");
      input.value = "1. e4 e5 (1... c5 2. Nf3) 2. Nf3";
      input.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    await click("Import PGN branches");
    await click("View imported branch 2");
    await click("Add analysis line to repertoire");
    assert.match(document.body.textContent, /2 branches will be saved/);
    assert.match(document.body.textContent, /Add this line to A repertoire/);
    await submit("Add line");
    assert.deepEqual(deliveries.at(-1).route, { fen: gameRoute.fen, moves: ["e2e4", "c7c5", "g1f3"] });
    assert.deepEqual(deliveries.at(-1).variations, [{ fen: gameRoute.fen, moves: ["e2e4", "e7e5", "g1f3"] }]);
    assert.equal(deliveries.at(-1).destination.repertoire_id, "saved");
    assert.equal(local.has(journalKey), false, "accepted branch command settles its exact journal");

    acceptedStartMode = false;
    await openLibrary();
    await click("View saved lines");
    await click("A saved line 0");
    await click("e5");
    await click("Branch here");
    await click("Analyze position");
    await click("Paste PGN");
    await act(async () => {
      const input = document.querySelector(".analysis-pgn textarea");
      input.value = "1. e4 e5 2. Nf3 (2. Bc4)";
      input.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    branchPgn = "hold";
    await click("Import PGN branches");
    assert.ok(releaseBranchPgn);
    await click("1. e4");
    assert.match(document.body.textContent, /Return to the starting position/);
    assert.equal(document.querySelector(".analysis-pgn"), null, "PGN authoring cannot open before Branch here's fixed floor");
    const validBranchPgn = { main: { fen: gameRoute.fen, moves: ["e2e4", "e7e5", "g1f3"] },
      variations: [{ fen: gameRoute.fen, moves: ["e2e4", "e7e5", "f1c4"] }] };
    await act(async () => releaseBranchPgn(Response.json(validBranchPgn)));
    assert.match(document.body.textContent, /0 continuation plies/, "late import from the old cursor cannot replace the branch");
    branchPgn = validBranchPgn;
    await click("1… e5");
    if (button("Paste PGN")) await click("Paste PGN");
    await act(async () => {
      const input = document.querySelector(".analysis-pgn textarea");
      input.value = "1. e4 e5 2. Nf3 (2. Bc4)";
      input.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    await click("Import PGN branches");
    assert.match(document.body.textContent, /2 branches will be saved/);
    const deeperBranch = { fen: gameRoute.fen, moves: [...validBranchPgn.main.moves, "d7d6"] };
    branchPgn = { main: deeperBranch, variations: [] };
    await act(async () => document.querySelector(".analysis-pgn a").click());
    await act(async () => {
      const input = document.querySelector(".analysis-pgn textarea");
      input.value = "1. e4 e5 2. Nf3 d6";
      input.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    await click("Import PGN branches");
    assert.match(document.body.textContent, /2 branches will be saved/, "a deeper import retains the earlier sibling");
    await click("1… e5");
    const draftBoard = () => document.querySelector(".openings-board [aria-label='Interactive chessboard']");
    const showDraftPosition = async moves => {
      const expected = new Chess(gameRoute.fen);
      for (const move of moves) expected.move(move);
      await waitForHandoff(() => document.querySelector(".openings-board .board-display").dataset.fen === expected.fen(), "manual draft board position");
      await act(() => new Promise(resolve => setTimeout(resolve, 5)));
    };
    await showDraftPosition(validBranchPgn.main.moves.slice(0, 2));
    await act(async () => playBoardMove(window, draftBoard(), "f1c4"));
    await showDraftPosition(validBranchPgn.variations[0].moves);
    assert.match(document.body.textContent, /2 branches will be saved/, "manually selecting an existing sibling cannot duplicate it");
    await click("1… e5");
    await showDraftPosition(validBranchPgn.main.moves.slice(0, 2));
    await act(async () => playBoardMove(window, draftBoard(), "g1f3"));
    await showDraftPosition(validBranchPgn.main.moves);
    assert.match(document.body.textContent, /2 branches will be saved/, "a clicked prefix keeps the existing complete leaf");
    await act(async () => playBoardMove(window, draftBoard(), "d7d6"));
    await showDraftPosition(deeperBranch.moves);
    assert.match(document.body.textContent, /2 branches will be saved/, "completing the selected leaf cannot retain its prefix as another variation");
    await click("1… e5");
    browseHandoff = true;
    await click("Similar positions");
    await waitForHandoff(() => button("Nc3 · Distance 2"), "ordinary draft comparison");
    await click("Nc3 · Distance 2");
    await click("Edit similar reply");
    await waitForHandoff(() => document.querySelector(".opening-nearby .analysis-pgn a"), "draft comparison editor");
    await act(async () => document.querySelector(".opening-nearby .analysis-pgn a").click());
    await act(async () => {
      const input = document.querySelector(".opening-nearby .analysis-pgn textarea");
      input.value = "3. Nc3 d6 (3. c3 d6)";
      input.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    holdContext = true;
    libraryHidden = true;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    const nestedBeforeDraftReturn = nestedSavedLineReads;
    libraryHidden = false;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    assert.equal(document.querySelector(".opening-nearby textarea"), null);
    assert.equal(nestedSavedLineReads, nestedBeforeDraftReturn, "nested draft editor waits for outer profile");
    await act(async () => confirmContext());
    holdContext = false;
    await waitForHandoff(() => document.querySelector(".opening-nearby .analysis-pgn textarea"), "draft comparison editor reauthorization");
    const restoredDraftPaste = document.querySelector(".opening-nearby .analysis-pgn textarea");
    assert.equal(restoredDraftPaste.value || restoredDraftPaste.defaultValue, "3. Nc3 d6 (3. c3 d6)");
    assert.equal(nestedSavedLineReads, nestedBeforeDraftReturn + 1);
    branchPgn = { main: { fen: gameRoute.fen, moves: [...sicilianEntry, "b1c3", "d7d6"] },
      variations: [{ fen: gameRoute.fen, moves: [...sicilianEntry, "c2c3", "d7d6"] }] };
    await click("Import PGN branches");
    await click("Add imported branches to repertoire");
    assert.match(document.body.textContent, /Save or discard this line draft/);
    assert.match(document.body.textContent, /2 branches will be saved/);
    await click("Discard imported branches and return to line");
    await click("Show all legal moves");
    await click("c3");
    await click("Use c3 in this edit");
    replacementCase = "accepted";
    const comparisonEditsBefore = replacementRequests.length;
    await click("Preview reply replacement");
    await click("Save and return to comparison");
    assert.equal(replacementRequests.length, comparisonEditsBefore + 1);
    assert.equal(replacementRequests.at(-1).line_id, "similar-sicilian");
    assert.match(document.body.textContent, /2 branches will be saved/);
    browseHandoff = false;
    branchPgn = validBranchPgn;
    await submit("Add line");
    assert.equal(deliveries.at(-1).start_at, 2, document.body.textContent);
    assert.deepEqual(deliveries.at(-1).route, deeperBranch);
    assert.deepEqual(deliveries.at(-1).variations, validBranchPgn.variations);
    assert.match(deliveries.at(-1).request, /^[a-f0-9-]{36}$/);
    assert.equal(deliveries.at(-1).dataset, "A");
    assert.equal(local.has(journalKey), false, "the ordinary Branch here save settles its exact command");

    await openLibrary();
    await click("Create a line");
    const importControl = document.querySelector('textarea[aria-label="Opening PGN or FEN"]').closest("details").querySelector("summary");
    assert.match(importControl.textContent, /Paste or upload PGN/);
    assert.equal(importControl.parentElement.hasAttribute("open"), true, "pasted moves are available immediately");
    await click("Analyze position");
    if (button("Paste PGN")) await click("Paste PGN");
    await act(async () => {
      const input = document.querySelector(".analysis-pgn textarea");
      input.value = "1. e4 e5 2. Nf3 (2. Bc4)";
      input.dispatchEvent(new window.Event("input", { bubbles: true }));
      const name = button("Save opening").closest("form").querySelector("input");
      name.value = "New imported branches";
      name.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    await click("Import PGN branches");
    const earlierParked = JSON.stringify({ source: "browser", dataset: "A", continuationId: "earlier-unsaved-draft",
      fen: gameRoute.fen, moves: gameRoute.moves, start_at: 2, color: "white", destination: "new" });
    session.set(parkedA, earlierParked);
    const deliveriesBeforeBlockedLibrarySave = deliveries.length;
    await submit("Save opening");
    assert.equal(deliveries.length, deliveriesBeforeBlockedLibrarySave, "ordinary library cannot replace an earlier parked draft");
    assert.equal(session.get(parkedA), earlierParked);
    assert.equal(local.has(journalKey), false);
    assert.match(document.body.textContent, /Resume or discard the retained opening continuation/);
    session.delete(parkedA);
    saveOpeningReply = command => {
      const retained = JSON.parse(local.get(journalKey));
      assert.equal(retained.source, "library");
      assert.equal(retained.dataset, "A");
      assert.deepEqual(retained.saveRequest, command, "persist all branches before the ordinary New save");
      assert.equal(continuationLockHeld, true);
      throw new TypeError("Reply lost");
    };
    await submit("Save opening");
    const libraryCommand = deliveries.at(-1);
    const libraryJournal = local.get(journalKey);
    assert.equal(libraryCommand.dataset, "A");
    assert.match(libraryCommand.request, /^[a-f0-9-]{36}$/);
    assert.deepEqual(libraryCommand.destination, { kind: "new" });
    assert.deepEqual(libraryCommand.route, validBranchPgn.main);
    assert.deepEqual(libraryCommand.variations, validBranchPgn.variations);
    assert.equal(button("Discard line draft").disabled, true);
    assert.match(document.body.textContent, /Retry the same save/);

    dataset = "B";
    saveOpeningReply = command => {
      assert.deepEqual(command, libraryCommand);
      return Response.json({ code: "other_opening_dataset", error: "Wrong Tempo profile." }, { status: 409 });
    };
    await submit("Retry save");
    assert.equal(local.get(journalKey), libraryJournal, "a wrong-profile rejection cannot retire the exact request");
    assert.match(document.body.textContent, /Return to the original Tempo profile/);
    await act(async () => root.unmount());
    await mount();
    assert.equal(button("Resume line draft"), undefined, "a different profile cannot resume a library save");
    assert.equal(local.get(journalKey), libraryJournal);

    dataset = "A";
    await act(async () => root.unmount());
    await mount();
    await click("Resume line draft");
    assert.match(document.body.textContent, /2 branches will be saved/);
    saveOpeningReply = command => {
      assert.deepEqual(command, libraryCommand);
      return Response.json({ id: "accepted-library-opening", repertoire: { id: "new-book", color: command.color } });
    };
    await submit("Retry save");
    assert.deepEqual(deliveries.at(-1), libraryCommand);
    assert.equal(local.has(journalKey), false);
    assert.equal(document.querySelector("h1").textContent, "Openings", "ordinary accepted authoring stays in the repertoire library");

    await click("View saved lines");
    await click("Add a line");
    if (button("Analyze position")) await click("Analyze position");
    if (button("Paste PGN")) await click("Paste PGN");
    await act(async () => {
      const input = document.querySelector(".analysis-pgn textarea");
      input.value = "1. e4 e5 2. Nf3 (2. Bc4)";
      input.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    await click("Import PGN branches");
    saveOpeningReply = () => Response.json({ code: "invalid_opening_save", error: "Correct the proposed line." }, { status: 400 });
    await submit("Add line");
    const rejectedLibraryCommand = deliveries.at(-1);
    assert.equal(rejectedLibraryCommand.destination.repertoire_id, "saved");
    assert.equal(JSON.parse(local.get(journalKey)).saveRequest, null, "typed rejection releases only the exact command");
    assert.match(document.body.textContent, /Correct the proposed line/);
    saveOpeningReply = undefined;
    await submit("Add line");
    assert.notEqual(deliveries.at(-1).request, rejectedLibraryCommand.request);
    assert.equal(local.has(journalKey), false);

    await openLibrary();
    await click("Create a line");
    await changeAddField("Practice color", "black");
    await changeAddField("Repertoire", "saved/white");
    assert.match(document.body.textContent, /This repertoire is for White/);
    await changeAddField("Repertoire", "new");
    const practice = [...document.querySelectorAll("form label")].find(label => label.textContent.startsWith("Practice color"));
    assert.equal(practice.querySelector("select").value, "black", "a new repertoire remembers the chosen side");
    await changeAddField("Practice color", "white");
    await playA3();
    saveOpeningReply = undefined;
    dataset = "B";
    await submit("Save opening");
    const fresh = deliveries.at(-1);
    assert.equal(fresh.dataset, "A");
    assert.match(fresh.request, /^[a-f0-9-]{36}$/);
    assert.match(document.body.textContent, /Return to the original Tempo profile/);
    assert.equal(Boolean(button("Study saved line")), false);
    dataset = "A";
    for (const reply of [() => { throw new TypeError("Lost accepted save"); }, () => Response.json({})]) {
      saveOpeningReply = reply;
      await submit("Retry save");
      assert.deepEqual(deliveries.at(-1), fresh);
      assert.deepEqual(JSON.parse(local.get(journalKey)).saveRequest, fresh);
      assert.equal(Boolean(button("Study saved line")), false);
    }
    saveOpeningReply = undefined;
    await submit("Retry save");
    assert.deepEqual(deliveries.at(-1), fresh);
    assert.equal(local.has(journalKey), false);
    assert.ok(button("Study saved line"), "the confirmed line is ready to study");
    await click("View saved lines");
    await click("Edit line");
    await click("Cancel");
    assert.equal(Boolean(button("Study saved line")), false, "entering an edit retires the last save shortcut before any deletion");
    // An uncertain trim was retained earlier. Browse and Library can both
    // explicitly retry it while a browser lock delays journal admission.
    const retainedTrim = { name: "Retained trim fixture", expectedRepertoire: { id: "saved", color: "white" },
      expectedArchived: false, command: { kind: "trim_route", dataset: "A", line_id: "line-0", revision: 3,
        moves: ["e2e4"] } };
    const trimKey = "tempo-line-edit:A";
    local.set(trimKey, JSON.stringify(retainedTrim));
    await click("Browse");
    await waitForHandoff(() => button("Retry deletion"), "Browse mounts retained trim retry");
    const beforeTrim = replacementRequests.length;
    holdTrimLocks = true;
    await click("Retry deletion");
    assert.equal(heldTrimLocks.length, 1, "Browse journal admission is held");
    await openLibrary();
    await waitForHandoff(() => button("Retry save"), "Library mounts retained exact trim retry");
    await click("Retry save");
    assert.equal(replacementRequests.length, beforeTrim, "neither origin dispatched before the journal lock was released");
    assert.equal(local.get(trimKey), JSON.stringify(retainedTrim));
    assert.doesNotMatch(document.body.textContent, /Retained trim fixture saved\./);
    holdTrimLocks = false;
    await act(async () => { for (const release of heldTrimLocks.splice(0)) await release(); });
    await waitForHandoff(() => replacementRequests.length === beforeTrim + 1, "live Library retry dispatches once after Browse leaves");
    assert.deepEqual(replacementRequests.at(-1), retainedTrim.command);
    await waitForHandoff(() => !local.has(trimKey), "verified receipt settles the exact journal bytes");
    assert.match(document.body.textContent, /Retained trim fixture saved\./);
    assert.deepEqual(unexpected, []);
  } finally {
    if (root) await act(async () => root.unmount());
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else delete globalThis[key];
    }
  }
});
