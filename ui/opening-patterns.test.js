import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";

test("Opening Patterns reads visible evidence and drafts at a terminal opponent departure", async t => {
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: fileURLToPath(new URL(".", import.meta.url)),
    entryPoints: ["src/opening_patterns.jsx"],
    bundle: true,
    platform: "node",
    format: "cjs",
    external: ["react", "react-dom"],
    loader: { ".svg": "dataurl" },
    write: false,
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const { OpeningPatterns } = module.exports;
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  const book = { id: "italian", color: "white", example_line: "Italian Game" };
  const replay = { dataset: "fixture", id: "first", route: { fen: "", moves: ["e2e4","e7e5","g1f3","g8f6"] } };
  const expected = { days: "30" };
  let exampleReads = 0;
  let admissions = 0;
  let draft;
  let basis = "today";
  let offered;
  let gameRead;
  t.mock.method(globalThis, "fetch", async (path, options) => {
    const request = new URL(path, "http://tempo.test");
    switch (request.pathname) {
      case "/api/context":
        return Response.json({ dataset: replay.dataset });
      case "/api/openings/repertoires":
        return Response.json([book]);
      case "/api/openings/patterns":
        if (options.method === "POST") {
          admissions++;
          assert.deepEqual(JSON.parse(options.body), { dataset: replay.dataset, repertoire: book.id, color: book.color });
          return Response.json({ status: "preparing" });
        }
        assert.equal(request.searchParams.get("days"), expected.days);
        if (request.searchParams.has("pattern")) {
          exampleReads++;
          if (request.searchParams.get("pattern") === "miss") {
            return Response.json({ dataset:replay.dataset,games_state:"preparing",study_state:"ready",
              moves:[{ played:"Nc3",games:0,study:1 }],examples:[] });
          }
          return Response.json({dataset: replay.dataset,games_state:"ready",study_state:"ready",
            moves: [{ played: "Nf6", games: 3, study: 0 }],
            examples: [{ source: "games", reference: replay.id, ply: 4, played: "Nf6", day: "2026-12-04" }]});
        }
        return Response.json({ dataset: replay.dataset, basis, games: { state: "ready", evaluated: 7 },
          study:{ state:"ready", evaluated:2 }, rows:[{ id:"gap", kind:"gap", games:3, study:0,
            example_move:"Nf6",move_count:1,last_seen:"2026-12-04" },
            {id:"miss",kind:"miss",games:0,study:1,expected:"Nf3",example_move:"Nc3",
              move_count:1,last_seen:"2026-12-04"}]});
      case "/api/games/archive/first":
        gameRead = request.searchParams.get("dataset");
        return Response.json(replay);
      default:
        assert.fail("Unexpected Opening Patterns request " + request.pathname);
    }
  });
  try {
    t.mock.timers.enable({ apis: ["setTimeout"] });
    await act(async () => { root.render(createElement(OpeningPatterns, {onDraft: value => { draft = value; }})); });
    assert.match(document.querySelector("main").textContent, /Games · 7 games evaluated/);
    assert.match(document.querySelector("main").textContent, /Study · 2 graded plays evaluated/);
    assert.equal(exampleReads, 0);
    assert.equal(admissions, 1);
    basis = "tomorrow";
    await act(async () => { t.mock.timers.tick(2500); });
    assert.equal(admissions, 2, "a ready scope still gives the worker a bounded reclamation turn at rollover");
    await act(async () => { document.querySelector("button.pattern-row").click(); });
    assert.equal(exampleReads, 1);
    offered = [...document.querySelectorAll("button")].find(button => button.textContent.trim() === "Add line");
    assert.ok(offered);
    await act(async () => { offered.click(); });
    assert.equal(gameRead, replay.dataset);
    assert.deepEqual(draft, { ...replay.route, start_at: 4, color: "white", destination: book, uncoveredReply: "Nf6" });
    await act(async () => {
      [...document.querySelectorAll(".pattern-row")].find(button => button.textContent.includes("Nf3")).click();
    });
    assert.deepEqual([...document.querySelectorAll(".pattern-moves tbody td")].map(cell => cell.textContent), ["—", "1"]);
  } finally {
    await act(async () => { root.unmount(); });
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.window;
    delete globalThis.document;
  }
});
