import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { Chess } from "chess.js";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement as h, useState } from "react";
import { createRoot } from "react-dom/client";
import { assertOpponentArrow, installBoardGeometry, pressBoardKey } from "./board-fixture.js";

test("mounted board shortcuts use the visible viewer and its existing move actions", async t => {
  const { document, window } = parseHTML("<html><body><main></main><aside></aside></body></html>");
  const restoreGeometry = installBoardGeometry(window);
  window.matchMedia = () => ({ matches: true });
  const globals = {
    document, window, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
  };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, globalThis[key]]));
  Object.assign(globalThis, globals);
  const portal = document.querySelector("aside");
  const root = createRoot(document.querySelector("main"));
  try {
    const { outputFiles: [bundle] } = await build({
      stdin: {
        contents: `export { Replay, ChessBoard } from "./src/board.jsx";
          export { WorkspaceBoard } from "./src/opening_workspace.jsx";
          export { AnnotationBoard } from "./src/marked_cards.jsx";
          export { PuzzleBoard } from "./src/puzzle_play.jsx";`,
        resolveDir: fileURLToPath(new URL(".", import.meta.url)),
      },
      bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"], write: false,
    });
    const module = { exports: {} };
    new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
    const { Replay, ChessBoard, WorkspaceBoard, AnnotationBoard, PuzzleBoard } = module.exports;
    const game = new Chess();
    game.move("e4");
    const fen = game.fen();
    const moves = ["e7e5", "g1f3", "b8c6"];
    const positions = moves.map(move => {
      game.move({ from: move.slice(0, 2), to: move.slice(2) });
      return game.fen();
    });
    const route = { fen, moves };
    const sounds = { cancel() {}, play() {} };
    const seeks = [];
    function Viewers({ secondary, covered, overlay }) {
      const [ply, setPly] = useState(0);
      return h("div", null,
        h("section", { id: "replay", inert: covered },
          h(Replay, { route, color: "black", ply, sounds, controlsTarget: portal,
            onPly: next => { seeks.push(next); setPly(next); } },
          h("a", { href: "/original" }, "Original game"))),
        secondary && h("section", { id: "static" }, h(ChessBoard, { game, orientation: "white", identity: "static" })),
        h("input"),
        h("div", { id: "draft" }, h("span", null, "Draft")),
        h("div", { tabIndex: 0, role: "region", "aria-label": "Archive scroll area" }),
        overlay && h("dialog", { open: true }, h("button", null, "Dismiss")));
    }
    const frame = () => act(() => new Promise(resolve => requestAnimationFrame(resolve)));
    const render = async element => { await act(async () => root.render(element)); await frame(); };
    const replay = () => document.querySelector("#replay .board-display");
    const button = label => [...document.querySelectorAll("button")]
      .find(element => (element.getAttribute("aria-label") ?? element.textContent) === label);
    const click = async label => { await act(async () => button(label).click()); await frame(); };
    async function key(target, value, options) {
      let event;
      await act(async () => { event = pressBoardKey(window, target, value, options); });
      await frame();
      return event.defaultPrevented;
    }

    await render(h(Viewers));
    document.querySelector("#draft").setAttribute("contenteditable", "true");
    assert.equal(replay().dataset.fen, fen);
    assertOpponentArrow(replay());
    await click("Next move");
    assert.equal(replay().dataset.fen, positions[0]);
    assertOpponentArrow(replay());
    await key(replay(), "ArrowLeft");
    assert.equal(replay().dataset.fen, fen);
    await key(button("Next move"), "ArrowRight", { shiftKey: true });
    assert.equal(replay().dataset.fen, positions[2]);
    assert.equal(await key(replay(), "ArrowRight", { repeat: true }), true);
    assert.deepEqual(seeks, [1, 0, 3], "an endpoint repeat has no effect");
    await key(portal.querySelector(".moves button"), "Home");
    assert.equal(replay().dataset.fen, fen);
    await key(button("Next move"), "End");
    assert.equal(replay().dataset.fen, positions[2]);
    for (const shortcut of ["Home", "ArrowLeft", "f"]) {
      assert.equal(await key(portal.querySelector("a"), shortcut), false, "unrelated links keep their keys");
    }
    assert.equal(replay().dataset.fen, positions[2]);
    const archiveRegion = document.querySelector('[aria-label="Archive scroll area"]');
    assert.equal(await key(archiveRegion, "ArrowLeft"), false, "an unrelated scroll region keeps its arrows");
    assert.equal(await key(archiveRegion, "f"), false, "an unrelated scroll region does not target the board");
    assert.equal(replay().dataset.fen, positions[2]);
    await key(document.body, "ArrowLeft", { repeat: true });
    assert.equal(replay().dataset.fen, positions[1]);
    assertOpponentArrow(replay(), "g1f3");
    const samePosition = replay().dataset.positionIdentity;
    await key(document.body, "f");
    await key(replay(), "f", { repeat: true });
    assert.equal(replay().dataset.orientation, "white");
    assert.equal(replay().dataset.positionIdentity, samePosition);
    assertOpponentArrow(replay(), "g1f3");

    for (const target of [document.querySelector("input"), document.querySelector("#draft span")]) {
      assert.equal(await key(target, "f"), false);
      assert.equal(await key(target, "ArrowLeft"), false);
    }
    assert.equal(await key(replay(), "f", { ctrlKey: true }), false);
    assert.equal(await key(replay(), "ArrowLeft", { isComposing: true }), false);

    await render(h(Viewers, { secondary: true }));
    const staticBoard = document.querySelector("#static .board-display");
    assert.equal(await key(document.body, "f"), false);
    assert.equal(await key(document.body, "ArrowLeft"), false);
    await key(staticBoard, "f");
    assert.equal(staticBoard.dataset.orientation, "black");
    assert.equal(replay().dataset.orientation, "white");
    assert.equal(replay().dataset.fen, positions[1]);
    const replayShell = replay().closest(".board-shell");
    replayShell.hidden = true;
    assert.equal(await key(button("Previous move"), "ArrowLeft"), false);
    replayShell.hidden = false;
    replayShell.style.visibility = "hidden";
    assert.equal(await key(button("Previous move"), "ArrowLeft"), false);
    replayShell.style.visibility = "";
    await render(h(Viewers, { covered: true, secondary: true }));
    assert.equal(await key(button("Previous move"), "ArrowLeft"), false);
    await render(h(Viewers, { overlay: true }));
    assert.equal(await key(document.body, "ArrowLeft"), false);
    assert.equal(await key(button("Dismiss"), "f"), false);
    assert.equal(replay().dataset.fen, positions[1]);

    await render(h(Viewers, { secondary: true }));
    const scroller = document.querySelector("#replay");
    scroller.style.overflowY = "auto";
    let visibleTop = 450;
    scroller.getBoundingClientRect = () => ({ top: visibleTop });
    Object.defineProperties(scroller, {
      clientTop: { value: 0 },
      clientHeight: { value: 250 },
    });
    assert.equal(await key(replay(), "ArrowLeft"), false, "the focused board is fully clipped");
    assert.equal(await key(document.body, "f"), true, "the clipped board cannot compete with the visible board");
    assert.equal(document.querySelector("#static .board-display").dataset.orientation, "black");
    visibleTop = 250;
    assert.equal(await key(document.body, "f"), false, "both boards are visible when the replay is partially clipped");
    assert.equal(await key(replay(), "ArrowLeft"), true);
    assert.equal(replay().dataset.fen, positions[0]);

    function Editor({ neutral = false }) {
      const [ply, seek] = useState(0);
      const history = game.history({ verbose: true }).slice(1);
      return h(WorkspaceBoard, {
        identity: "editor", orientation: "black", learnerColor: neutral ? undefined : "black", game: new Chess(positions[ply - 1] ?? fen),
        history, ply, seek, onMove: () => assert.fail("A shortcut submitted a move"),
        analysis: { data: { legal: new Map([["g8f6", {}]]), sources: { stockfish: { value: { kind: "empty" } } } }, arrows: [] },
      }, h("a", { href: "/analysis" }, "External analysis"));
    }
    const board = () => document.querySelector("main .board-display");
    await render(h(Editor));
    await key(board(), "ArrowRight");
    assert.equal(board().dataset.fen, positions[0]);
    assert.equal(board().querySelector(".tempo-board-keyboard-square"), null);
    await key(board(), "ArrowRight", { shiftKey: true });
    assert.equal(board().dataset.fen, positions[2]);
    assert.equal(await key(document.querySelector('a[href="/analysis"]'), "Home"), false);
    assert.equal(board().dataset.fen, positions[2]);
    await key(board(), "ArrowLeft");
    assertOpponentArrow(board(), "g1f3");
    await click("Flip board");
    assert.equal(board().dataset.orientation, "white");
    assertOpponentArrow(board(), "g1f3");
    await key(board(), "f");
    assert.equal(board().dataset.orientation, "black");
    await render(h(Editor, { neutral: true }));
    assertOpponentArrow(board());
    await render(h(Editor));
    assertOpponentArrow(board(), "g1f3");

    function Annotations() {
      const [ply, onPly] = useState(0);
      return h(AnnotationBoard, { route, ply, onPly, shapes: [] });
    }
    await render(h(Annotations));
    await key(button("Next position"), "ArrowRight");
    assert.equal(board().dataset.fen, positions[0]);
    await key(board(), "f");
    await key(board(), "ArrowRight", { shiftKey: true });
    assert.equal(board().dataset.fen, positions[2]);
    assert.equal(board().dataset.orientation, "white");

    const requests = [];
    t.mock.method(globalThis, "fetch", async (path, options) => {
      requests.push({ path, method: options?.method, body: options?.body });
      if (path === "/api/analysis/threat") return Response.json({ status: "unavailable" });
      return Response.json({ move: [], played: [] });
    });
    const puzzle = { dataset: "test", play: 19, step: 0, mode: "study", color: "black",
      puzzle: "fixture", fen, legal: ["e7e5"], last_move: null, result: null, solution: null };
    await render(h(PuzzleBoard, { view: puzzle, sounds, scope: "study" }));
    assert.equal(await key(board(), "ArrowRight", { shiftKey: true }), false);
    assert.equal(await key(board(), "Enter"), false);
    assert.equal(await key(board(), "x"), false);
    assert.deepEqual(requests, []);
    const settled = { ...puzzle, result: { rating: "Again" }, legal: [], solution: route };
    await render(h(PuzzleBoard, { view: settled, sounds, scope: "study" }));
    await click("Review solution");
    assert.equal(board().dataset.fen, positions[0]);
    await key(board(), "Home");
    assert.equal(board().dataset.fen, fen);
    assert.match(document.querySelector('[aria-label="Solution review"]').textContent, /Starting position/);
    await key(board(), "ArrowRight", { shiftKey: true });
    assert.equal(board().dataset.fen, positions[2]);
    assertOpponentArrow(board());
    await key(board(), "ArrowLeft");
    assertOpponentArrow(board(), "g1f3");
    await key(board(), "ArrowRight");
    assert.ok(requests.every(({ path, method }) => path.includes("move-glyphs/") &&
      !path.includes("step=null") && method !== "POST"));
    assert.equal(await key(board(), "x"), true);
    await act(() => new Promise(resolve => setTimeout(resolve, 150)));
    assert.deepEqual(requests.filter(({ method }) => method === "POST"), [
      { path: "/api/analysis/threat", method: "POST", body: JSON.stringify({ fen: positions[2] }) },
    ]);
    await click("Close review");
    assert.equal(await key(board(), "x"), false);

    const castle = { fen: "r3k2r/8/8/8/8/8/8/R3K2R b KQkq - 0 1", moves: ["e8g8"] };
    const promote = { fen: "4k3/8/8/8/8/8/p7/4K3 b - - 0 1", moves: ["a2a1q"] };
    for (const special of [castle, promote]) {
      await render(h(Replay, { route: special, color: "white", ply: 1, sounds, onPly() {} }));
      assertOpponentArrow(board(), special.moves[0]);
      await render(h(Replay, { route: special, color: "white", ply: 0, sounds, onPly() {} }));
      assertOpponentArrow(board());
    }
    await render(null);
    assert.equal(await key(document.body, "f"), false);
  } finally {
    await act(async () => root.unmount());
    restoreGeometry();
    Object.assign(globalThis, previous);
  }
});

test("a discarded response retains only its own board cue until cancellation settles", async t => {
  const { createBoardSounds } = await import("./src/sounds.js");
  const sounds = createBoardSounds();
  const cleanup = Promise.withResolvers();
  let calls = 0, cancelled = 0, other = 0, stream;
  t.mock.method(globalThis, "fetch", async url => {
    if (!url.endsWith("/capture.mp3")) {
      other++;
      return new Response(new Uint8Array(0));
    }
    if (++calls > 1) return new Response(new Uint8Array(0));
    return new Response(new ReadableStream({
      start(controller) { stream = controller; },
      async cancel() { cancelled++; await cleanup.promise; },
    }), {status:503});
  });
  try {
    sounds.preload();
    await new Promise(resolve => setImmediate(resolve));
    sounds.preload();
    assert.ok(other > 0);
    assert.deepEqual({calls,cancelled}, {calls:1,cancelled:1});
    cleanup.resolve();
    await new Promise(resolve => setImmediate(resolve));
    sounds.preload();
    assert.equal(calls, 2);
  } finally {
    cleanup.resolve();
    if (!cancelled) stream?.close();
  }
});
