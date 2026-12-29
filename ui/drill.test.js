import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { build } from "esbuild";
import { Chess } from "chess.js";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { assertOpponentArrow, installBoardGeometry, playBoardMove, pressBoardKey } from "./board-fixture.js";

async function withDrill({ context, repertoirePage, filterReply, reply, props, boardGlobals }, exercise) {
  const { outputFiles: [bundle] } = await build({
    stdin: { contents: 'export { Drill } from "./src/drill.jsx";',
      resolveDir: fileURLToPath(new URL(".", import.meta.url)) },
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"],
    loader: { ".svg": "dataurl" }, write: false,
  });
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  const restoreGeometry = boardGlobals ? installBoardGeometry(window) : () => {};
  window.matchMedia = () => ({ matches: true });
  const calls = [];
  let revision = 0;
  const globals = {
    window, document, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
    sessionStorage: { getItem: () => null, setItem() {}, removeItem() {} },
    fetch: async (path, options) => {
      if (path === "/api/context") return Response.json({dataset: context ? context() : props?.opening?.dataset ?? "test"});
      const body = options.body && JSON.parse(options.body);
      calls.push({ path, body });
      if (path.startsWith("/api/openings/repertoires")) {
        const query = new URL(path, "https://localhost").searchParams;
        return Response.json(repertoirePage(query.get("after")));
      }
      const rejection = path === "/api/drill/filter" && await filterReply(body);
      if (rejection) return rejection;
      if (reply) return reply(path, body);
      if (path === "/api/drill/stop") return Response.json({ stopped: true });
      return Response.json({ session_id: body.session_id, incarnation: "issued",
        color: "white", revision: revision++, status: "empty", fen: "", legal_moves: [] });
    },
    ...boardGlobals,
  };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, globalThis[key]]));
  Object.assign(globalThis, globals);
  const mod = { exports: {} };
  new Function("module", "exports", "require", bundle.text)(mod, mod.exports, createRequire(import.meta.url));
  const root = createRoot(document.querySelector("main"));
  const click = element => act(async () => {
    assert.ok(element && !element.disabled);
    element.dispatchEvent(new window.Event("click", { bubbles: true }));
  });
  const button = text => [...document.querySelectorAll("button")].find(node => node.textContent.trim() === text);
  const render = extra => act(async () => root.render(createElement(mod.exports.Drill, { ...props, ...extra })));
  try {
    await render();
    await exercise({ document, calls, click, button, render, navigate: () => act(async () => root.render(null)) });
  } finally {
    await act(async () => root.unmount());
    Object.assign(globalThis, previous);
    restoreGeometry();
  }
}

const choice = (id, example_line = id) => ({ id, color: "white", example_line, name_revision: 0 });

test("mounted Drill keeps the learner glide when a fast reply advances playback", async t => {
  const position = new Chess();
  const before = position.fen();
  position.move("e4");
  const preview = position.fen();
  position.move("e5");
  const after = position.fen();
  const accepted = Promise.withResolvers();
  t.mock.timers.enable({ apis: ["setTimeout", "Date"], now: 1000 });
  t.mock.method(performance, "now", () => Date.now());
  const tick = ms => act(async () => t.mock.timers.tick(ms));
  await withDrill({
    props: { opening: { color: "white", dataset: "test", repertoire: "open", line: "line" }, playbackDelayMs: 100 },
    boardGlobals: {
      getComputedStyle: () => ({ getPropertyValue: () => "" }),
      requestAnimationFrame: callback => setTimeout(() => callback(performance.now()), 1),
      cancelAnimationFrame: clearTimeout,
      ResizeObserver: class { observe() {} disconnect() {} },
    },
    reply: async (path, body) => {
      if (path === "/api/drill/stop") return Response.json({stopped:true});
      const session = { session_id: body.session_id, incarnation: "issued", color: "white", status: "playing" };
      if (path === "/api/drill/start") return Response.json({
        ...session, revision: 0, fen: before, revealed_uci: "e2e4", legal_moves: ["e2e4"],
      });
      assert.equal(path, "/api/drill/move");
      await accepted.promise;
      return Response.json({ ...session, revision: 1, fen: after, last_move: "e7e5", legal_moves: ["g1f3"],
        playback: { before, moves: ["e2e4", "e7e5"], reset: false } });
    },
  }, async ({ document, calls, click, button, render }) => {
    const window = document.defaultView;
    // Geometry is installed before mounting.
    const board = () => document.querySelector('[aria-label="Interactive chessboard"]');
    const fen = () => board().getAttribute("data-fen");
    assert.equal(fen(), before);
    assert.match(document.body.textContent, /Again · Queued for Study review/);
    assert.match(document.body.textContent, /Correct the move/);
    await act(async () => {
      pressBoardKey(window, board(), "ArrowRight");
      pressBoardKey(window, board(), "ArrowLeft", { shiftKey: true });
      pressBoardKey(window, board(), "Enter");
      pressBoardKey(window, board(), "f");
    });
    assert.equal(board().dataset.orientation, "black");
    assert.equal(fen(), before);
    assert.equal(calls.length, 1, "board shortcuts do not submit Drill commands");
    assert.equal(button("Play shown move"), undefined);
    await act(async () => pressBoardKey(window, board(), "f"));
    await tick(700);
    await act(async () => playBoardMove(window, board(), "e2e4"));
    await tick(5);
    assert.equal(fen(), preview, "the learner move previews immediately");
    assertOpponentArrow(board());
    await tick(1);
    await tick(69);
    await act(async () => accepted.resolve());
    assert.equal(fen(), preview, "the accepted reply must stage the opponent move");
    assert.deepEqual(calls.slice(1), [{ path: "/api/drill/move", body: {
      session_id: calls[0].body.session_id, incarnation: "issued", revision: 0, uci: "e2e4",
    } }]);
    await render({ playbackDelayMs: 125 });

    await tick(110);
    await tick(1);
    await tick(124);
    assert.equal(fen(), preview, "the updated pause applies before the automatic reply");
    await tick(1);
    assert.equal(fen(), after, "a fast receipt does not restart the learner glide");
    await tick(1);
    assertOpponentArrow(board(), "e7e5");
    assert.equal(board().getAttribute("aria-disabled"), "true");
    await render({ overlayOpen: true });
    await tick(500);
    assert.equal(board().getAttribute("aria-disabled"), "true", "the overlay holds input");
    await render({ overlayOpen: false });
    await tick(1);
    assert.equal(fen(), after);
    assert.equal(board().getAttribute("aria-disabled"), "false", "an elapsed glide does not start over after the hold");
    await tick(1);
    assertOpponentArrow(board(), "e7e5");
    assert.match(document.body.textContent, /Move 2 · Opponent played e7–e5. Your move/);
    assert.equal(calls.length, 2, "playback never resubmits an accepted ply");
  });
});

test("Drill automatically restarts only a clean line after 1.5 visible seconds", async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const tick = ms => act(async () => t.mock.timers.tick(ms));
  const game = new Chess();
  game.move("e4");
  for (const mode of ["clean", "corrected", "single", "interrupted"]) {
    const opening = mode === "single" ? { color: "white", dataset: "A", repertoire: "book", line: "line" } : undefined;
    let interrupted = mode === "interrupted";
    await withDrill({
      props: { opening }, repertoirePage: () => [],
      boardGlobals: {
        getComputedStyle: () => ({ getPropertyValue: () => "" }),
        requestAnimationFrame: callback => setTimeout(callback, 1), cancelAnimationFrame: clearTimeout,
        ResizeObserver: class { observe() {} disconnect() {} },
      },
      reply: (path, body) => {
        const session = { session_id: body.session_id, incarnation: "issued", color: "white", legal_moves: [] };
        if (path === "/api/drill/restart") {
          if (interrupted) { interrupted = false; throw new Error("interrupted"); }
          return Response.json({ ...session, revision: 8, status: "empty", fen: "" });
        }
        assert.ok(["/api/drill/start", "/api/drill/resume"].includes(path));
        return Response.json({ ...session, revision: 7, status: "complete", fen: game.fen(),
          had_miss_or_reveal: mode === "corrected" });
      },
    }, async ({ calls, click, button, document, render }) => {
      if (!opening) await click(button("White"));
      const restarts = () => calls.filter(c => c.path === "/api/drill/restart");
      const resume = () => act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
      if (mode === "clean" || mode === "interrupted") {
        await tick(1000);
        await render({ overlayOpen: true });
        await tick(2000);
        await render({ overlayOpen: false });
        await click(button("Repertoires"));
        await tick(2000);
        await click(button("Close"));
        await tick(1499);
        assert.equal(restarts().length, 0);
        assert.equal(button("Next line"), undefined);
        await tick(1);
        assert.equal(restarts().length, 1);
        if (mode === "interrupted") {
          await resume();
          await tick(3000);
          assert.equal(restarts().length, 1);
          await click(button("Next line"));
        }
      } else {
        await resume();
        await tick(3000);
        assert.equal(restarts().length, 0);
        await click(button(opening ? "Practice again" : "Next line"));
      }
      await tick(3000);
      assert.equal(restarts().length, mode === "interrupted" ? 2 : 1);
      for (const { body } of restarts()) assert.deepEqual(body, {
        session_id: calls[0].body.session_id, incarnation: "issued", revision: 7,
      });
    });
  }
});

test("mounted Drill loads choices on open and only reopens the confirmed filter", async () => {
  const firstApply = Promise.withResolvers();
  await withDrill({
    repertoirePage: () => [choice("italian", "Italian"), choice("gambit", "King's Gambit")],
    filterReply: body => body.repertoire_ids.length ? firstApply.promise : undefined,
  }, async ({ document, calls, click, button }) => {
    assert.ok(button("Black"));
    assert.equal(calls.length, 0);
    await click(button("White"));
    assert.equal(calls.length, 1);
    const start = calls[0].body;
    assert.deepEqual(start, { session_id: start.session_id, color: "white", dataset:"test", general:true });
    await click(button("Repertoires"));
    assert.equal(calls[1].path, "/api/openings/repertoires?dataset=test&learner_color=white");
    for (const input of document.querySelectorAll("input")) await click(input);
    await click(button("Apply"));
    assert.deepEqual(calls[2], { path: "/api/drill/filter", body: {
      session_id: start.session_id, incarnation: "issued", revision: 0,
      repertoire_ids: ["italian", "gambit"],
    } });
    assert.equal(button("Repertoires").disabled, true);
    assert.equal(document.querySelector("fieldset").hasAttribute("disabled"), true);
    await act(async () => firstApply.resolve());
    await click(button("Repertoires (2)"));
    assert.ok([...document.querySelectorAll("input")].every(input => input.checked));
    await click(button("All repertoires"));
    await click(button("Apply"));
    assert.deepEqual(calls[4].body.repertoire_ids, []);
    await click(button("Stop"));
    assert.equal(calls[5].path, "/api/drill/stop");
    assert.equal(calls[5].body.revision, 2);
  });
});

test("mounted Drill edits oversized filters and replays only uncertain deliveries", async () => {
  const rows = Array.from({ length: 260 }, (_, index) =>
    choice(`${String(index).padStart(3, "0")}-${"é".repeat(125)}`, `Repertoire ${index + 1}`));
  let deliveries = 0;
  await withDrill({
    repertoirePage: after => {
      const start = after ? rows.findIndex(row => row.id === after) + 1 : 0;
      return rows.slice(start, start + 50);
    },
    filterReply: () => {
      deliveries += 1;
      if (deliveries === 1) return new Response(null, { status: 413 });
      if (deliveries === 2) throw new Error("Delivery interrupted");
    },
  }, async ({ document, calls, click, button }) => {
    await click(button("White"));
    await click(button("Repertoires"));
    for (let start = 0; start < rows.length; start += 50) {
      if (start > 0) await click(button("Load more repertoires"));
      const inputs = [...document.querySelectorAll("input")].slice(start);
      for (const input of inputs) await click(input);
    }
    const filterCalls = () => calls.filter(call => call.path === "/api/drill/filter");
    assert.equal(button("Apply").disabled, true);
    assert.match(document.querySelector('[role="alert"]').textContent, /Select fewer repertoires/);
    assert.equal(filterCalls().length, 0);

    await click(button("All repertoires"));
    const [first, second] = document.querySelectorAll("input");
    await click(first);
    await click(second);
    await click(button("Apply"));
    assert.equal(button("Apply").disabled, true);
    assert.equal(button("Retry"), undefined);
    assert.equal(button("Repertoires").getAttribute("aria-expanded"), "true");
    assert.equal(button("Try again").disabled, false);
    await click(second);
    await click(button("Apply"));
    assert.equal(button("Apply").disabled, true);
    await click(second);
    await click(button("Retry"));
    const [rejected, interrupted, retry] = filterCalls();
    assert.deepEqual(rejected.body.repertoire_ids, [rows[0].id, rows[1].id]);
    assert.deepEqual(interrupted.body.repertoire_ids, [rows[0].id]);
    assert.deepEqual(retry, interrupted);
    assert.equal(rejected.body.revision, retry.body.revision);
    assert.equal(button("Repertoires (1)").getAttribute("aria-expanded"), "false");
  });
});

test("mounted Drill recovers an expired filter command with the last confirmed selection", async () => {
  await withDrill({
    repertoirePage: () => [choice("italian"), choice("gambit")],
    filterReply: body => body.repertoire_ids.includes("gambit")
      ? Response.json({ code: "drill_session_expired", error: "Session expired" }, { status: 409 })
      : undefined,
  }, async ({ document, calls, click, button }) => {
    await click(button("White"));
    await click(button("Repertoires"));
    await click(document.querySelectorAll("input")[0]);
    await click(button("Apply"));
    await click(button("Repertoires (1)"));
    const [italian, gambit] = document.querySelectorAll("input");
    await click(italian);
    await click(gambit);
    await click(button("Apply"));
    await click(button("Retry"));

    const commands = calls.filter(call => call.path.startsWith("/api/drill/"));
    assert.deepEqual(commands.map(call => call.path), [
      "/api/drill/start", "/api/drill/filter", "/api/drill/filter", "/api/drill/start",
    ]);
    assert.deepEqual(commands[1].body.repertoire_ids, ["italian"]);
    assert.deepEqual(commands[2].body.repertoire_ids, ["gambit"]);
    assert.deepEqual(commands[3].body.repertoire_ids, ["italian"]);
    assert.notEqual(commands[3].body.session_id, commands[0].body.session_id);
    await click(button("Repertoires (1)"));
    assert.deepEqual([...document.querySelectorAll("input")].map(input => input.checked), [true, false]);
  });
});

test("Drill keeps the session address until Stop is acknowledged", async () => {
  let stops = 0;
  await withDrill({
    reply: async (path, body) => {
      if (path === "/api/drill/stop") {
        if (++stops === 1) return Response.json({error:"Stop unavailable"}, {status:503});
        return Response.json({stopped:true});
      }
      return Response.json({session_id:body.session_id,incarnation:"issued",revision:0,
        color:"white",status:"empty",fen:"",legal_moves:[]});
    },
  }, async ({calls,click,button}) => {
    await click(button("White"));
    await click(button("Stop"));
    assert.ok(button("Retry stop"));
    assert.equal(button("White"),undefined);
    await click(button("Retry stop"));
    assert.ok(button("White"));
    const deliveries = calls.filter(call=>call.path === "/api/drill/stop");
    assert.deepEqual(deliveries[0],deliveries[1]);
  });
});

test("Drill revision conflict resumes the same session", async () => {
  let resumed = false;
  await withDrill({
    repertoirePage: () => [choice("italian")],
    filterReply: () => undefined,
    reply: async (path, body) => {
      if (path === "/api/drill/filter") {
        resumed = true;
        return Response.json({code:"drill_revision_conflict",error:"Session advanced"}, {status:409});
      }
      return Response.json({session_id:body.session_id,incarnation:"issued",revision:resumed ? 1 : 0,
        color:"white",status:"empty",fen:"",legal_moves:[]});
    }
  }, async ({calls,click,button,document}) => {
    await click(button("White"));
    await click(button("Repertoires"));
    await click(document.querySelector("input"));
    await click(button("Apply"));
    await click(button("Retry"));
    const starts = calls.filter(call => call.path === "/api/drill/start");
    assert.equal(starts.length,1);
    assert.deepEqual(calls.find(call => call.path === "/api/drill/resume")?.body,
      {session_id:starts[0].body.session_id,incarnation:"issued"});
  });
});

test("Stop settles an expired session without allocating a replacement", async () => {
  await withDrill({
    reply: async (path, body) => {
      if (path === "/api/drill/stop") return Response.json({code:"drill_revision_conflict",error:"Session advanced"},{status:409});
      if (path === "/api/drill/stop-cursor") return Response.json({code:"drill_session_expired",error:"Session expired"},{status:409});
      assert.equal(path,"/api/drill/start");
      return Response.json({session_id:body.session_id,incarnation:"issued",revision:0,color:"white",
        status:"empty",fen:"",legal_moves:[]});
    },
  }, async ({calls,click,button}) => {
    await click(button("White"));
    await click(button("Stop"));
    assert.ok(button("White"));
    assert.deepEqual(calls.map(call => call.path), ["/api/drill/start","/api/drill/stop","/api/drill/stop-cursor"]);
  });
});

test("Stop recovers only the cursor after a lost Start and unavailable presentation", async () => {
  let stopped = false;
  await withDrill({
    boardGlobals: {
      getComputedStyle: () => ({ getPropertyValue: () => "" }),
      requestAnimationFrame: callback => setTimeout(() => callback(performance.now()), 1),
      cancelAnimationFrame: clearTimeout,
      ResizeObserver: class { observe() {} disconnect() {} },
    },
    reply: async (path, body) => {
      if (path === "/api/drill/start") throw new TypeError("Lost reply");
      if (path === "/api/drill/stop-cursor") return Response.json({session_id:body.session_id,
        incarnation:"issued", revision:1});
      if (path === "/api/drill/stop") {
        if (body.revision === 0) return Response.json({code:"drill_revision_conflict", error:"Advanced"}, {status:409});
        stopped = true;
        return Response.json({stopped:true});
      }
      return Response.json({code:"opening_answer_withheld", error:"Protected"}, {status:409});
    },
  }, async ({calls,click,button,document}) => {
    await click(button("White"));
    await click(button("Stop"));
    assert.ok(stopped);
    assert.ok(button("White"));
    assert.ok(!calls.some(call => call.path === "/api/drill/resume"));
    const session_id = calls[0].body.session_id;
    assert.deepEqual(calls.at(-2).body, {session_id});
    assert.deepEqual(calls.at(-1).body, {session_id, incarnation:"issued", revision:1});
  });
});

for (const scenario of ["accepted move", "undelivered reveal", "saved stop"]) {
  test("Stop settles the exact pending command first: " + scenario, async () => {
    const session = new Map();
    const position = scenario === "undelivered reveal";
    const move = scenario === "accepted move";
    const opening = position ? {color:"white",dataset:"test",repertoire:"r",line:"l",reviewLaunch:crypto.randomUUID()} : undefined;
    const deliveries = [], stops = [];
    let grades = 0;
    await withDrill({
      props: {opening},
      boardGlobals: {
        sessionStorage: { getItem:key=>session.get(key) ?? null, setItem:(key,value)=>session.set(key,value), removeItem:key=>session.delete(key) },
        getComputedStyle: () => ({ getPropertyValue: () => "" }),
        requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
        ResizeObserver: class { observe() {} disconnect() {} },
      },
      reply: async (path, body) => {
        const view = {session_id:body.session_id,incarnation:"issued",revision:0,status:"playing",
          color:"white",fen:new Chess().fen(),legal_moves:["e2e4","d2d4"]};
        if (path === "/api/drill/start") return Response.json(view);
        if (path === "/api/drill/stop") {
          stops.push(body);
          return Response.json({stopped:true});
        }
        assert.equal(path, move ? "/api/drill/move" : "/api/drill/reveal");
        deliveries.push(body);
        if (!move && deliveries.length <= 2) throw new TypeError("Not delivered");
        if (!grades) grades++;
        if (move && deliveries.length === 1) throw new TypeError("Lost receipt");
        return Response.json({...view,revision:1,revealed_uci:"e2e4"});
      },
    }, async ({calls,click,button,document,navigate,render}) => {
      if (!position) await click(button("White"));
      if (move) {
        await act(() => new Promise(resolve => setTimeout(resolve, 30)));
        await act(async () => playBoardMove(window, document.querySelector('[aria-label="Interactive chessboard"]'), "d2d4"));
        await act(() => new Promise(resolve => setTimeout(resolve, 30)));
      } else await click(button("Show move"));
      assert.equal(deliveries.length,1);
      const session_id = calls[0].body.session_id;
      const cursor = {session_id,incarnation:"issued",revision:0};
      if (scenario === "saved stop") {
        await navigate();
        session.set(JSON.stringify(["tempo.drill.session","white","test",null,null])+"/stop",JSON.stringify(cursor));
        await render();
      } else await click(button(position ? "Back to study options" : "Stop"));
      if (!move) {
        assert.deepEqual(stops,[]);
        assert.equal(grades,0);
        await click(button("Retry stop"));
      }
      assert.deepEqual(deliveries,Array(move ? 2 : 3).fill({...cursor,...(move && {uci:"d2d4"})}));
      assert.equal(grades,1);
      assert.deepEqual(stops,[{...cursor,revision:1}]);
      assert.ok(![...session.keys()].some(key=>key.includes("drill.pending") || key.endsWith("/stop")));
    });
  });
}

test("empty Drill returns the selected side or exact saved line to learning without grading", async () => {
  for (const opening of [undefined, { dataset: "A", repertoire: "italian", line: "main", color: "black" }]) {
    const learned = [];
    await withDrill({
      props: { opening, onLearn: color => learned.push(color) },
      reply: (path, body) => Response.json({ session_id: body.session_id, incarnation: "empty",
        color: body.color, revision: 0, status: "empty", fen: "", legal_moves: [] }),
    }, async ({ calls, click, button }) => {
      if (!opening) await click(button("Black"));
      assert.deepEqual(calls.map(c => c.path), ["/api/drill/start"]);
      assert.equal(calls[0].body.color, "black");
      assert.equal(calls[0].body.line, opening?.line);
      await click(button(opening ? "Learn new moves" : "Learn a saved opening"));
      assert.deepEqual(learned, ["black"]);
      assert.equal(calls.length, 1);
    });
  }
});

test("Drill recovers a lost restart and retains that draw after a move and remount", async () => {
  const store = storage => ({ getItem: key => storage.get(key) ?? null,
    setItem: (key, value) => storage.set(key, value), removeItem: key => storage.delete(key) });
  const session = new Map();
  let duplicate;
  const shared = new Map();
  const fen = new Chess().fen();
  let revision = 0;
  const options = {
    props: { opening: { color: "white", dataset: "test", repertoire: "open", line: "line" }, playbackDelayMs: 0 },
    boardGlobals: {
      localStorage: store(shared), sessionStorage: store(session),
      getComputedStyle: () => ({ getPropertyValue: () => "" }),
      requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
      ResizeObserver: class { observe() {} disconnect() {} },
    },
    reply: async path => {
      if (path === "/api/drill/restart") {
        revision++;
        throw new Error("lost");
      }
      if (path === "/api/drill/stop") return Response.json({ stopped: true });
      assert.ok(["/api/drill/start", "/api/drill/resume"].includes(path));
      return Response.json({ session_id: "fixed", incarnation: "issued", color: "white", status: "playing",
        revision, fen, legal_moves: ["e2e4"], playback: revision < 2 || revision === 3 ? { before: fen, moves: [], reset: true } : null });
    },
  };
  const look = document => {
    const { palette, set } = document.querySelector(".board-shell").dataset;
    assert.ok(palette && set);
    return [palette, set];
  };
  let first, restarted;
  await withDrill(options, async ({ document, button, click }) => {
    first = look(document);
    duplicate = new Map(session);
    await click(button("Restart line"));
  });
  await withDrill(options, async ({ document }) => {
    restarted = look(document);
    assert.notDeepEqual(restarted, first, "fixed address gives distinct draws for these revisions");
  });
  revision = 2;
  await withDrill(options, async ({ document }) => assert.deepEqual(look(document), restarted));
  // A duplicated tab inherited only the original session state. Its old
  // Start response must not replace the other tab's accepted restart.
  options.boardGlobals.sessionStorage = store(new Map(duplicate));
  revision = 0;
  await withDrill(options, async ({ document, calls }) => {
    assert.deepEqual(look(document), first);
    revision = 2;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    assert.equal(calls.at(-1).path, "/api/drill/resume");
    assert.deepEqual(look(document), restarted);
  });
  // Another restart is recorded before a delayed revision 2 reaches
  // the original copied tab. Its next Resume advances to the newer root.
  revision = 3;
  let newer;
  await withDrill(options, async ({ document }) => {
    newer = look(document);
    assert.notDeepEqual(newer, restarted);
  });
  options.boardGlobals.sessionStorage = store(duplicate);
  revision = 2;
  await withDrill(options, async ({ document, button, click }) => {
    assert.deepEqual(look(document), restarted, "delayed revision 2 belongs to root 1");
    revision = 4;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    assert.deepEqual(look(document), newer);
    assert.equal(shared.size, 1);
    await click(button("Back to study options"));
    assert.equal(shared.size, 0);
  });
});

test("Position Review leaves no round storage when navigating away during Start", async () => {
  const launch = crypto.randomUUID();
  const accessed = [];
  const pending = Promise.withResolvers();
  const stopped = [];
  await withDrill({
    props: { opening: { color: "white", dataset: "test", repertoire: "open", line: "line", reviewLaunch: launch } },
    boardGlobals: { localStorage: { getItem: key => { accessed.push(key); return null; }, setItem: key => accessed.push(key) }, sessionStorage: {
      getItem: key => { accessed.push(key); return null; },
      setItem: key => accessed.push(key),
      removeItem: key => accessed.push(key),
    } },
    reply: async (path, body) => {
      if (path === "/api/drill/start") return pending.promise;
      stopped.push({ path, body });
      return Response.json({ stopped: true });
    },
  }, async ({ calls, navigate }) => {
    assert.equal(calls[0].body.session_id, launch);
    await navigate();
    await act(async () => pending.resolve(Response.json({ session_id: launch, incarnation: "issued",
      color: "white", revision: 0, status: "playing", fen: new Chess().fen(), legal_moves: ["e2e4"],
      playback: { before: new Chess().fen(), moves: [], reset: true } })));
  });
  const [{ path, body }] = stopped;
  assert.equal(path, "/api/drill/stop");
  assert.equal(body.session_id, launch);
  assert.deepEqual(accessed.filter(key => key.endsWith("/look-round") || key.startsWith("tempo.drill.look.")), []);
});

test("Drill replays an uncertain reveal before Start and confirms Again after server restart", async () => {
  const session = new Map();
  const opening = { color: "white", dataset: "test", repertoire: "open", line: "line", name: "Initial" };
  const reveals = [];
  await withDrill({
    props: { opening },
    boardGlobals: {
      sessionStorage: { getItem: key => session.get(key) ?? null,
        setItem: (key, value) => session.set(key, value), removeItem: key => session.delete(key) },
      getComputedStyle: () => ({ getPropertyValue: () => "" }),
      requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
      ResizeObserver: class { observe() {} disconnect() {} },
    },
    reply: async (path, body) => {
      if (path === "/api/drill/reveal") {
        reveals.push(body);
        if (reveals.length === 1) throw new TypeError("Lost reply");
        return Response.json({code:"drill_miss_accepted", error:"Expired"}, {status:409});
      }
      assert.equal(path, "/api/drill/start");
      return Response.json({ session_id: body.session_id, incarnation: "issued", color: "white",
        status: "playing", revision: 0, fen: new Chess().fen(), legal_moves: ["e2e4"] });
    },
  }, async ({ calls, document, button, click, navigate, render }) => {
    await click(button("Show move"));
    assert.match(document.body.textContent, /Lost reply/);
    await navigate();
    await render({ opening: { ...opening, name: undefined } });
    assert.deepEqual(calls.map(call => call.path), ["/api/drill/start", "/api/drill/reveal", "/api/drill/reveal"]);
    assert.deepEqual(reveals[0], reveals[1]);
    assert.match(document.body.textContent, /Again saved in Study/);
    assert.equal(button("Show move"), undefined);
    await click(button("Retry"));
    assert.equal(calls.at(-1).path, "/api/drill/start");
    assert.notEqual(calls.at(-1).body.session_id, reveals[0].session_id);
    assert.ok(button("Show move"));
  });
});

test("Position Review preserves the launch through lost reveal and retry, then releases it after confirmation", async () => {
  const session = new Map();
  const opening = { color:"white", dataset:"test", repertoire:"open", line:"line", reviewLaunch:crypto.randomUUID() };
  const reveals = [], stopped = [];
  const lost = Promise.withResolvers();
  await withDrill({
    props: { opening },
    boardGlobals: {
      sessionStorage: { getItem: key => session.get(key) ?? null,
        setItem: (key, value) => session.set(key, value), removeItem: key => session.delete(key) },
      getComputedStyle: () => ({ getPropertyValue: () => "" }),
      requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
      ResizeObserver: class { observe() {} disconnect() {} },
    },
    reply: async (path, body) => {
      const view = { session_id:body.session_id, incarnation:"issued", color:"white",
        status:"playing", revision:0, fen:new Chess().fen(), legal_moves:["e2e4"] };
      if (path === "/api/drill/start") return Response.json(view);
      if (path === "/api/drill/stop") {
        stopped.push(body);
        return Response.json({stopped:true});
      }
      assert.equal(path, "/api/drill/reveal");
      reveals.push(body);
      if (reveals.length === 1) return lost.promise;
      if (reveals.length === 2) throw new TypeError("Lost retry");
      return Response.json({...view,revision:1,revealed_uci:"e2e4"});
    },
  }, async ({ document, button, click, navigate, render }) => {
    await click(button("Show move"));
    await navigate();
    await act(async () => lost.reject(new TypeError("Lost reply")));
    assert.deepEqual(stopped, []);
    await render();
    assert.match(document.body.textContent, /Lost retry/);
    await navigate();
    assert.deepEqual(stopped, []);
    await render({opening:{...opening, reviewLaunch:crypto.randomUUID()}});
    assert.deepEqual(reveals, Array(3).fill({session_id:opening.reviewLaunch, incarnation:"issued", revision:0}));
    assert.deepEqual(stopped, [{session_id:opening.reviewLaunch, incarnation:"issued", revision:1}]);
    assert.match(document.body.textContent, /Previous drill saved as Again/);
    assert.doesNotMatch(document.body.textContent, /Correct the move/);
    assert.equal(session.size, 0);
  });
});

for (const result of ["accepted", "undelivered", "stale_dataset"]) {
  const accepted = result === "accepted";
  test("general Drill isolates and recovers a lost reveal across dataset changes: " + result, async () => {
    const session = new Map(), effects = new Set();
    let dataset = "original";
    const deliveries = [];
    await withDrill({
      context: () => dataset,
      boardGlobals: {
        sessionStorage: {getItem:key=>session.get(key) ?? null,setItem:(key,value)=>session.set(key,value),removeItem:key=>session.delete(key)},
        getComputedStyle: () => ({getPropertyValue: () => ""}),
        requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
        ResizeObserver: class { observe() {} disconnect() {} },
      },
      reply: async (path, body) => {
        const view = {session_id:body.session_id,incarnation:"issued",color:"white",status:"playing",
          revision:0,fen:new Chess().fen(),legal_moves:["e2e4"]};
        if (path === "/api/drill/start") return Response.json(view);
        assert.equal(path,"/api/drill/reveal");
        deliveries.push({dataset,body});
        if (accepted || deliveries.length > 1) effects.add(dataset);
        if (deliveries.length === 1 && result === "stale_dataset") {
          return Response.json({code:result,error:"Dataset changed"}, {status:409});
        }
        if (deliveries.length === 1) throw new TypeError("Offline");
        return Response.json({...view,revision:1,revealed_uci:"e2e4"});
      },
    }, async ({document,calls,button,click,navigate,render}) => {
      await click(button("White"));
      await click(button("Show move"));
      await navigate();
      dataset = "replacement";
      await render();
      if (button("White")) await click(button("White"));
      assert.equal(deliveries.length,1);
      const starts = calls.filter(call=>call.path.endsWith("/start")).map(call=>call.body);
      assert.deepEqual(starts.map(body=>[body.dataset,body.general]),[["original",true],["replacement",true]]);
      assert.notEqual(starts[0].session_id,starts[1].session_id);
      assert.equal(effects.size,Number(accepted));
      await act(async()=>{
        Object.defineProperty(document,"hidden",{value:true,configurable:true});
        document.dispatchEvent(new window.Event("visibilitychange"));
      });
      dataset = "original";
      await act(async()=>{
        Object.defineProperty(document,"hidden",{value:false,configurable:true});
        document.dispatchEvent(new window.Event("visibilitychange"));
      });
      assert.deepEqual(deliveries,[deliveries[0],deliveries[0]]);
      assert.deepEqual([...effects],["original"]);
      assert.match(document.body.textContent,/Again · Queued for Study review/);
    });
  });
}

test("a selected opening cannot be launched on a replacement dataset", async () => {
  await withDrill({context:()=>"replacement", props:{opening:{color:"white",dataset:"original",repertoire:"r",line:"l"}}},
    async ({calls,document})=>{
      assert.deepEqual(calls,[]);
      assert.match(document.body.textContent,/dataset changed/i);
    });
});

for (const change of ["before reveal", "before Stop", "during Stop"]) {
  test("visible Drill can exit and recover when the dataset changes " + change, async () => {
    const session = new Map(), requests = [];
    let dataset = "original";
    await withDrill({
      context: () => dataset,
      boardGlobals: {
        sessionStorage: {getItem:key=>session.get(key) ?? null,setItem:(key,value)=>session.set(key,value),removeItem:key=>session.delete(key)},
        getComputedStyle: () => ({getPropertyValue: () => ""}),
        requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
        ResizeObserver: class { observe() {} disconnect() {} },
      },
      reply: async (path, body) => {
        const view = {session_id:body.session_id,incarnation:"issued",color:"white",status:"playing",
          revision:0,fen:new Chess().fen(),legal_moves:["e2e4"]};
        if (path === "/api/drill/start") return Response.json(view);
        assert.equal(path,"/api/drill/reveal");
        requests.push(body);
        if (change === "during Stop" && requests.length === 2) dataset = "replacement";
        if (dataset === "replacement") return Response.json({code:"stale_dataset",error:"Dataset changed"}, {status:409});
        if (requests.length === 1) throw new TypeError("Offline");
        return Response.json({...view,revision:1,revealed_uci:"e2e4"});
      },
    }, async ({calls,document,button,click,navigate,render}) => {
      await click(button("White"));
      if (change === "before reveal") dataset = "replacement";
      await click(button("Show move"));
      const key = [...session.keys()].find(key=>key.includes("drill.pending"));
      const intent = session.get(key);
      assert.ok(intent);
      if (change === "before Stop") dataset = "replacement";
      await click(button("Stop"));
      assert.equal(requests.length,change === "during Stop" ? 2 : 1);
      assert.ok(button("White"));
      assert.equal(session.get(key),intent);
      assert.ok(!calls.some(call=>call.path.includes("/stop")));
      await click(button("White"));
      assert.equal(calls.at(-1).body.dataset,"replacement");
      await navigate();
      dataset = "original";
      await render();
      assert.deepEqual(requests.at(-1),JSON.parse(intent).body);
      assert.match(document.body.textContent,/Again · Queued for Study review/);
      assert.ok(!session.has(key));
    });
  });
}
