import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { Chess } from "chess.js";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { installBoardGeometry, playBoardMove } from "./board-fixture.js";

async function loadExport(path) {
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: fileURLToPath(new URL(".", import.meta.url)),
    entryPoints: [path], bundle: true, platform: "node", format: "cjs",
    external: ["react", "react-dom"], write: false, loader: { ".svg": "dataurl" },
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  return module.exports;
}

test("Study notes recover the same save at the original game ply and reopen in Games", async t => {
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.HTMLElement.prototype.showModal = function () { this.setAttribute("open", ""); };
  window.HTMLElement.prototype.close = function () { this.removeAttribute("open"); };
  const storage = new Map();
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true,
    sessionStorage: { getItem: key => storage.get(key) ?? null, setItem: (key, value) => storage.set(key, value),
      removeItem: key => storage.delete(key) },
  });
  const root = createRoot(document.querySelector("main"));
  const edits = [];
  const original = { game: "original/game", ply: 29, revision: 0, text: "" };
  const payload = { dataset: "dataset", request: "a".repeat(32), revision: 0, text: "Qxd4 wins the knight immediately." };
  let committed = original;
  let deliverings = 0;
  try {
    const { PositionNote } = await loadExport("src/position_note.jsx");
    const key = `tempo.position-note:${JSON.stringify(["dataset", "original/game", 29])}`;
    const study = { dataset: "dataset", attempt: 2 };
    sessionStorage.setItem(key, JSON.stringify(payload));
    t.mock.method(globalThis, "fetch", async (path, init) => {
      const expected = "/api/games/archive/original%2Fgame/notes/29";
      if (init?.method === "POST") {
        assert.equal(path, expected);
        const body = JSON.parse(init.body);
        edits.push(body);
        if (body.request !== payload.request && body.revision !== committed.revision) {
          return Response.json({ code: "note_conflict" }, { status: 409 });
        }
        committed = { ...original, text: body.text, revision: body.revision + 1 };
        if (!deliverings++) throw new Error("Lost response");
        return Response.json(committed);
      }
      assert.ok(["/api/study/notes/2?dataset=dataset", expected + "?dataset=dataset"].includes(path), path);
      return Response.json(committed);
    });
    const render = address => act(async () => {
      root.render(address ? createElement(PositionNote, { key: address.attempt ?? address.game, address, onClose() {} }) : null);
    });
    const submit = () => act(async () => {
      document.querySelector("form").dispatchEvent(new window.Event("submit", { bubbles: true, cancelable: true }));
    });
    await render(study);

    assert.equal(document.querySelector("textarea").defaultValue, payload.text);
    await submit();
    assert.equal(document.querySelector('[role="alert"]').textContent, "Lost response");
    assert.equal(sessionStorage.getItem(key), JSON.stringify(payload));
    await render(null);
    await render(study);
    await submit();
    assert.deepEqual(edits, [payload, payload]);
    assert.equal(sessionStorage.getItem(key), null);
    assert.equal(document.querySelector('[role="status"]').textContent, "Note saved.");
    const game = { dataset: "dataset", game: original.game, ply: original.ply };
    await render(game);
    assert.equal(document.querySelector("textarea").defaultValue, payload.text);

    const draft = "Check the countercapture on f6.";
    await render(null);
    sessionStorage.setItem(key, JSON.stringify({ ...payload, request: "b".repeat(32), revision: 1, text: draft }));
    committed = { ...committed, revision: 2, text: "Another tab edited this note." };
    await render(game);
    await submit();
    assert.match(document.querySelector('[role="alert"]').textContent, /has changed/);
    const refresh = [...document.querySelectorAll("button")].find(button => button.textContent === "Load latest version");
    await act(async () => refresh.click());
    assert.equal(document.querySelector("textarea").defaultValue, draft);
    await submit();
    assert.equal(edits.at(-1).revision, 2);
    assert.equal(edits.at(-1).text, draft);
  } finally {
    await act(async () => { root.unmount(); });
    for (const key of ["document", "window", "IS_REACT_ACT_ENVIRONMENT", "sessionStorage"]) delete globalThis[key];
  }
});

test("fork feedback names the actual payoff and keeps it out of blind moves", async () => {
  globalThis.window = { matchMedia: () => ({ matches: true }) };
  try {
    const { payoffDescription, decodePuzzle } = await loadExport("src/puzzle_play.jsx");
    const fen = "r4rk1/pp3ppp/4pn2/2Pp2P1/N2n4/1P3P2/1P1K3P/R4B1R b - - 0 17";
    assert.deepEqual(payoffDescription({ fen, moves: ["d4f3", "d2c3", "f3g5"] }),
      { notation: "…Nxf3+ Kc3 Nxg5", payoff: "Nxg5 takes the second pawn." });
    const blind = { play: 9, step: 0, puzzle: "exercise:9", dataset: "dataset", mode: "study", color: "black",
      fen, legal: new Chess(fen).moves({ verbose: true }).map(move => move.lan),
      last_move: null, result: null, solution: null };
    assert.deepEqual(decodePuzzle(blind, "study"), blind);
    assert.throws(() => decodePuzzle({ ...blind, payoff: true }, "study"), /incomplete/);
  } finally {
    delete globalThis.window;
  }
});

test("automatic tactic feedback uses saved root scores after any visible settled result", async t => {
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  try {
    const { decodeTacticFeedback, useGameTacticFeedback, GameTacticComparison } =
      await loadExport("src/game_tactic_feedback.jsx");
    const fen = "r4rk1/pp3ppp/4pn2/2Pp2P1/N2n4/1P3P2/1P1K3P/R4B1R b - - 0 17";
    const solution = { fen, moves: ["d4f3", "d2c3", "f3g5"] };
    const cp = white => ({ kind: "centipawns", white });
    const payload = { depth: 10, best: "d4f3", arrows: [["f3", "d2"], ["f3", "g5"]], best_score: cp(-300),
      game: { first_move: "d4b3", score: cp(-196) },
      tried: { first_move: "d4c2", score: { kind: "mate", winner: "white", moves: 3 } } };
    // A missing or malformed legacy arrow must never hide a valid comparison.
    assert.equal(decodeTacticFeedback(payload, fen, "d4f3").shapes, undefined);
    assert.equal(decodeTacticFeedback({ ...payload, arrows: "invalid" }, fen, "d4f3").best.san, "Nxf3+");

    const discoveredFen = "k7/8/8/3p4/8/8/N7/R6K w - - 0 1";
    const discovered = { depth: 10, best: "a2c3", arrows: [["a1", "a8"]], best_score: cp(300),
      game: { first_move: "h1g1", score: cp(0) } };
    assert.equal(decodeTacticFeedback(discovered, discoveredFen, "a2c3").shapes, undefined);
    assert.equal(decodeTacticFeedback(discovered, discoveredFen, "a2b4").differentBest, true);

    const calls = [];
    let denied = false;
    t.mock.method(globalThis, "fetch", async url => {
      calls.push(url);
      if (denied) return Response.json({code:"opening_answer_withheld"}, {status:409});
      if (url.includes("/8?")) return new Response(null, { status: 503 });
      if (url.includes("/12?")) return Response.json(discovered);
      if (!url.includes("/7?")) {
        return Response.json({ ...payload, arrows: [], tried: null, game_glyphs: ["blunder"] });
      }
      return Response.json(payload);
    });
    let shapes;
    function Feedback({ card, visible }) {
      const feedback = useGameTacticFeedback(card, visible);
      shapes = feedback?.shapes ?? [];
      return createElement(GameTacticComparison, { feedback });
    }
    const render = (puzzle, attempt = 7, visible = true) => act(async () => {
      root.render(createElement(Feedback, { card: { dataset: "test", attempt, puzzle }, visible }));
    });
    const content = () => document.querySelector("main").textContent;

    await render({ step: 0, result: null });
    await render({ step: 0, result: { rating: "Again" }, solution }, 7, false);
    assert.deepEqual(calls, []);
    await render({ step: 3, result: { rating: "Good" }, solution }, 10);
    assert.ok(document.querySelector('img[alt="Blunder"]'));
    assert.deepEqual(shapes, []);
    await render({ step: 2, result: { rating: "Again" }, solution }, 11);
    assert.ok(document.querySelector('img[alt="Blunder"]'));
    assert.deepEqual(shapes, []);
    const firstDecisionAgain = { step: 0, result: { rating: "Again" }, solution };
    await render(firstDecisionAgain);
    assert.deepEqual(calls, [10, 11, 7].map(id => `/api/study/tactic-feedback/${id}?dataset=test`));
    assert.deepEqual(shapes, []);
    assert.match(content(), /Best move · Nxf3\+ · \+3.00/);
    assert.match(content(), /\+1.96 \(1.04 pawns worse\)/);
    assert.match(content(), /Tried in Study.*Opponent gives mate in 3/);
    await render(firstDecisionAgain, 9); // Reveal has the same settled wire result.
    assert.ok(document.querySelector('img[alt="Blunder"]'));
    assert.doesNotMatch(content(), /Tried in Study/);
    assert.deepEqual(shapes, []);
    assert.deepEqual(calls, [10, 11, 7, 9].map(id => `/api/study/tactic-feedback/${id}?dataset=test`));
    await render(firstDecisionAgain, 8);
    assert.equal(content(), "");
    assert.deepEqual(shapes, []);
    assert.equal(calls.length, 5);
    await render({ ...firstDecisionAgain, solution: { fen: discoveredFen, moves: ["a2c3"] } }, 12);
    assert.deepEqual(shapes, []);
    assert.match(content(), /Best move · Nc3\+/);
    for (denied of [true, false]) {
      await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
      assert.equal(content().includes("Best move"), !denied);
      assert.deepEqual(shapes, [], "only the verified lesson supplies board clues");
      assert.equal(calls.at(-1), "/api/study/tactic-feedback/12?dataset=test");
      if (denied) assert.equal(content(), "");
      else assert.match(content(), /Best move · Nc3\+/);
    }
  } finally {
    await act(async () => root.unmount());
    for (const key of ["document", "window", "IS_REACT_ACT_ENVIRONMENT"]) delete globalThis[key];
  }
});

test("mounted puzzle shows checkmate on the disclosed board without waiting for annotations", async t => {
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: () => 1, cancelAnimationFrame: () => {} });
  const root = createRoot(document.querySelector("main"));
  const requests = [];
  const delayed = Promise.withResolvers();
  const fen = "7k/8/5KQ1/8/8/8/8/8 w - - 0 1";
  const legal = new Chess(fen).moves({ verbose: true }).map(move => move.lan);
  const blind = {
    dataset: "glyphs", play: 19, step: 0, mode: "study", color: "white",
    puzzle: "mate", fen, legal, last_move: null, result: null, solution: null,
  };
  try {
    let protectedRoot = false;
    const { PuzzleBoard, payoffDescription } = await loadExport("src/puzzle_play.jsx");
    t.mock.method(globalThis, "fetch", async (path, { signal }) => {
      assert.equal(path, "/api/move-glyphs/puzzle/19?dataset=glyphs&step=0");
      requests.push(signal);
      if (requests.length === 1) await delayed.promise;
      if (protectedRoot) return Response.json({code:"opening_answer_withheld"}, {status:409});
      return Response.json({ move: ["only_move"], played: ["white_better"] });
    });
    const sounds = { cancel() {}, play() {} };
    const render = (view, blocked = false) => act(async () =>
      root.render(createElement(PuzzleBoard, { view, blocked, sounds, scope: "study" })));
    const checkmate = () => document.querySelector('.tempo-board-surface img[alt="Checkmate"]');
    await render(blind);
    assert.equal(checkmate(), null);
    assert.deepEqual(requests, []);

    const game = new Chess(fen);
    game.move("Qg7#");
    const solution = { fen, moves: ["g6g7"] };
    const settled = { ...blind, fen: game.fen(), legal: [], step: 1, last_move: "g6g7", payoff: true,
      result: { rating: "Good" }, solution };
    await render(settled, true);
    assert.ok(!checkmate(), "an invalidated puzzle cannot draw a local mate badge");
    assert.deepEqual(requests, []);

    await render(settled);
    assert.ok(checkmate(), "a valid mate displays while the optional read is pending");
    assert.equal(requests.length, 1);
    assert.equal(requests[0].aborted, false);
    assert.doesNotMatch(document.body.textContent, /gives checkmate/);
    assert.equal(payoffDescription(solution).payoff, null);

    await render(settled, true);
    assert.ok(requests[0].aborted);
    assert.equal(checkmate(), null);
    await act(async () => delayed.resolve());
    assert.equal(document.querySelector('[alt="Only move"]'), null);
    assert.equal(document.querySelector('p.feedback [alt="White is better"]'), null);
    assert.equal(requests.length, 1, "a blocked puzzle cannot start a replacement read");

    await render(settled);
    assert.ok(checkmate());
    assert.ok(document.querySelector('[alt="Only move"]'));
    assert.ok(document.querySelector('p.feedback [alt="White is better"]'));
    assert.equal(requests.length, 2);
    const peer = new BroadcastChannel("tempo-opening-disclosure");
    const received = new BroadcastChannel("tempo-opening-disclosure");
    try {
      for (protectedRoot of [true, false]) {
        await act(async () => new Promise(resolve => {
          received.onmessage = resolve;
          peer.postMessage(null);
        }));
        assert.equal(Boolean(document.querySelector('[alt="Only move"]')), !protectedRoot);
        assert.equal(Boolean(document.querySelector('p.feedback [alt="White is better"]')), !protectedRoot);
      }
      assert.equal(requests.length, 4);
    } finally { peer.close(); received.close(); }
  } finally {
    delayed.resolve();
    await act(async () => root.unmount());
    for (const key of ["document", "window", "IS_REACT_ACT_ENVIRONMENT", "requestAnimationFrame", "cancelAnimationFrame"]) delete globalThis[key];
  }
});

test("mounted full-line review keeps nonduplicate glyphs for the exact submitted ply", async t => {
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: () => 1, cancelAnimationFrame: () => {} });
  const root = createRoot(document.querySelector("main"));
  const start = new Chess();
  const moves = ["e2e4", "e7e5", "g1f3"];
  const solution = { fen: start.fen(), moves };
  const cp = white => ({ kind: "centipawns", white });
  const comparison = { depth: 10, best: "e2e4", arrows: [], best_score: cp(300),
    game: { first_move: "f2f3", score: cp(200) }, game_glyphs: ["white_better"] };
  const defaultView = { dataset: "glyphs", play: 19, mode: "study", color: "white",
    puzzle: "line", fen: start.fen(), legal: [], last_move: null, result: { rating: "Again" }, solution };
  const sounds = { play() {}, cancel() {} };
  try {
    const { PuzzleBoard } = await loadExport("src/puzzle_play.jsx");
    const { useGameTacticFeedback } = await loadExport("src/game_tactic_feedback.jsx");
    const status = [];
    t.mock.method(globalThis, "fetch", async path => {
      status.push(path);
      if (path.includes("tactic-feedback/7")) return Response.json(comparison);
      if (path.includes("tactic-feedback/8")) return Response.json({ ...comparison, submitted_is_game: true });
      if (path.includes("tactic-feedback/9")) return Response.json({ ...comparison,
        tried: { first_move: "g1f3", score: cp(700) }, tried_glyphs: ["white_winning"] });
      if (path.includes("move-glyphs/")) return Response.json({ move: [], played: ["white_better", "white_winning"] });
      throw new Error(`Unexpected request ${path}`);
    });
    function Card({ view, attempt }) {
      const tacticFeedback = useGameTacticFeedback({ attempt, dataset: view.dataset, puzzle: view }, true);
      return createElement(PuzzleBoard, { view, scope: "study", sounds, tacticFeedback });
    }
    const render = (view, attempt) => act(async () => root.render(createElement(Card, { view, attempt })));
    start.move("e4");
    start.move("e5");
    await render({ ...defaultView, fen: start.fen(), step: 2, last_move: "e7e5" }, 7);
    const submitted = () => [...document.querySelectorAll("p.feedback")]
      .find(row => row.textContent.includes("Played in puzzle"));
    const glyphs = () => {
      assert.ok(submitted(), "submitted glyph row is visible");
      return [...submitted().querySelectorAll("img")].map(node => node.alt);
    };
    assert.deepEqual(glyphs(), ["White is better", "White is winning"]);
    assert.ok(status.includes("/api/study/tactic-feedback/7?dataset=glyphs"));

    await render({ ...defaultView, play: 20, step: 0 }, 8);
    assert.deepEqual(glyphs(), ["White is winning"], "same-game score covers only its displayed glyph");

    await render({ ...defaultView, play: 21, step: 0 }, 9);
    assert.deepEqual(glyphs(), ["White is better"], "another game move cannot cover the submitted glyph");

    await render({ ...defaultView, play: 22, step: 0, solution: { ...solution, moves: ["d2d4"] } }, 8);
    assert.deepEqual(glyphs(), ["White is better", "White is winning"], "a different displayed root cannot cover the submitted move");
  } finally {
    await act(async () => root.unmount());
    for (const key of ["document", "window", "IS_REACT_ACT_ENVIRONMENT", "requestAnimationFrame", "cancelAnimationFrame"]) delete globalThis[key];
  }
});

test("mounted puzzle requires the remaining guided line before Next", async t => {
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  const restore = installBoardGeometry(window);
  window.matchMedia = () => ({ matches: true });
  const globals = { document, window, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: fn => setTimeout(fn,0), cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ getPropertyValue: () => "" }),
    ResizeObserver: class { observe() {} disconnect() {} } };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key,globalThis[key]]));
  Object.assign(globalThis,globals);
  const root = createRoot(document.querySelector("main"));
  const moves = ["e2e4","e7e5","g1f3","b8c6","f1b5"];
  const fen = new Chess().fen();
  const commands = [];
  const position = step => {
    const board = new Chess(fen);
    for (const uci of moves.slice(0,step)) board.move({from:uci.slice(0,2),to:uci.slice(2,4)});
    return board.fen();
  };
  let view = { dataset:"fixture", play:17, puzzle:"line", mode:"study", color:"white", fen,
    step:0, legal:[], last_move:null, result:{rating:"Again"}, solution:{fen,moves},
    correction:{step:0,fen,guide:moves[0],last_move:null} };
  try {
    const { PuzzleBoard } = await loadExport("src/puzzle_play.jsx");
    let withheld = true;
    const practiceCommands = [];
    t.mock.method(globalThis,"fetch",async (path,options) => {
      if (path === "/api/tactics/plays/correction") {
        const body = JSON.parse(options.body);
        practiceCommands.push(body);
        return Response.json({dataset:body.dataset, activity:body.activity, step:body.step,
          accepted:true, code:"opening_answer_withheld"});
      }
      if (path === "/api/tactics/plays/18") {
        if (withheld) return Response.json({code:"opening_answer_withheld"}, {status:409});
        return Response.json({...view, correction:{step:5,fen:position(5),guide:null,last_move:moves[4]}});
      }
      if (!options.body) return Response.json(null);
      assert.equal(path,"/api/study/puzzle-correction");
      const input = JSON.parse(options.body);
      commands.push(input);
      assert.equal(input.played,moves[input.step]);
      const step = Math.min(input.step+2,moves.length);
      return Response.json({step,fen:position(step),guide:moves[step] ?? null,last_move:moves[step-1],
        playback:{before:position(input.step),moves:moves.slice(input.step,step)}});
    });
    const sounds = {cancel(){},play(){}};
    const render = () => root.render(createElement(PuzzleBoard,{key:view.play, view,scope:view.mode === "study" ? "study" : "game-puzzles",sounds,
       onView: next => {view=next;render();}, continuation:createElement("button",null,"Next puzzle")}));
    await act(async () => render());
    const board = () => document.querySelector('[aria-label="Interactive chessboard"]');
    const next = () => [...document.querySelectorAll("button")].find(button => button.textContent === "Next puzzle");
    const until = async predicate => {
      for (let n=0;n<200 && !predicate();n++) await act(() => new Promise(resolve => setTimeout(resolve,10)));
      assert.ok(predicate());
    };
    assert.equal(board().getAttribute("aria-disabled"),"true");
    assert.equal(document.querySelector(".learning-feedback")?.getAttribute("aria-label"),"Incorrect");
    await act(async () => playBoardMove(window,board(),moves[0]));
    assert.deepEqual(commands,[], "the red cue holds the board for its full interval");
    for (const step of [0,2,4]) {
      assert.equal(next(),undefined);
      await until(() => board().getAttribute("aria-disabled")==="false");
      assert.equal(board().dataset.fen,position(step));
      await act(async () => playBoardMove(window,board(),moves[step]));
      await until(() => view.correction.step > step);
      await until(() => board().dataset.fen === position(view.correction.step));
    }
    await until(next);
    assert.equal(view.result.rating,"Again");
    assert.deepEqual(commands.map(command=>command.played),["e2e4","g1f3","f1b5"]);
    assert.equal(board().dataset.fen,position(5));
    assert.equal(board().querySelectorAll(".cg-shapes g path[filter]").length,0,
      "the correction completion never draws an arrow for the original missed position");
    view = { ...view, play:18, mode:"practice",
      correction:{step:4,fen:position(4),guide:moves[4],last_move:moves[3]} };
    await act(async () => render());
    await until(() => board().getAttribute("aria-disabled")==="false");
    await act(async () => playBoardMove(window,board(),moves[4]));
    await until(() => board() === null);
    assert.match(document.body.textContent, /Finish the active Study/);
    assert.equal(board(), null);
    withheld = false;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    await until(next);
    assert.equal(board().dataset.fen, position(5));
    assert.deepEqual(practiceCommands, [{dataset:"fixture", activity:18, step:4, played:moves[4]}]);
  } finally {
    await act(async () => root.unmount());
    Object.assign(globalThis,previous);
    restore();
  }
});
