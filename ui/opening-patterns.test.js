import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";

async function mountFixture() {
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
  const cleanup = async () => {
    await act(async () => { root.unmount(); });
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.window;
    delete globalThis.document;
  };
  return { OpeningPatterns, document, window, root, cleanup };
}

test("Opening Patterns reads visible evidence and drafts at a terminal opponent departure", async t => {
  const { OpeningPatterns, document, window, root, cleanup } = await mountFixture();
  const book = { id: "italian", color: "white", example_line: "Italian Game" };
  const replay = { dataset: "fixture", id: "first", route: { fen: "", moves: ["e2e4","e7e5","g1f3","g8f6"] } };
  const expected = { days: "30" };
  let exampleReads = 0;
  let admissions = 0;
  let draft;
  let basis = "today";
  let offered;
  let hidden = false;
  const gameReads = [];
  Object.defineProperty(document, "hidden", { get: () => hidden });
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
        return new Promise(resolve => {
          gameReads.push({ dataset: request.searchParams.get("dataset"), signal: options.signal, resolve });
        });
      default:
        assert.fail("Unexpected Opening Patterns request " + request.pathname);
    }
  });
  try {
    t.mock.timers.enable({ apis: ["setTimeout"] });
    await act(async () => { root.render(createElement(OpeningPatterns, {onDraft: value => { draft = value; }})); });
    assert.match(document.querySelector("main").textContent, /Games · 7 games evaluated/);
    assert.match(document.querySelector("main").textContent, /Study · 2 graded plays evaluated/);
    let results = document.querySelector('table[aria-label="Opening pattern results"]');
    assert.deepEqual([...results.querySelectorAll("thead th")].map(cell => cell.textContent), ["Pattern", "Games", "Study", "Last seen"]);
    assert.equal(exampleReads, 0);
    assert.equal(admissions, 0, "reading a report may not start a job");
    basis = "tomorrow";
    await act(async () => { t.mock.timers.tick(2500); });
    assert.equal(admissions, 0, "day rollover is only a read");
    await act(async () => document.querySelector(".prepare-patterns").click());
    await act(async () => { t.mock.timers.tick(2500); });
    assert.equal(admissions, 1, "only an explicit preparation may admit work");
    await act(async () => { results.querySelector('th[scope="row"] button').click(); });
    assert.equal(exampleReads, 1);
    const detail = results.querySelector('table[aria-label="Pattern move counts"]')?.closest("td");
    assert.equal(detail.getAttribute("colSpan") ?? detail.getAttribute("colspan"), "4");
    assert.ok(detail.querySelector('table[aria-label="Examples"]'));
    offered = [...document.querySelectorAll("button")].find(button => button.textContent.trim() === "Add line");
    assert.ok(offered);
    await act(async () => { offered.click(); });
    assert.equal(gameReads[0].dataset, replay.dataset);
    assert.equal(offered.disabled, true);
    await act(async () => {
      hidden = true;
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
    const aborted = gameReads[0].signal.aborted;
    await act(async () => { gameReads[0].resolve(Response.json(replay)); });
    assert.deepEqual([aborted, draft], [true, undefined], "hiding cancels the lookup and prevents a late editor handoff");
    await act(async () => { offered.click(); });
    assert.equal(gameReads.length, 1, "a hidden panel admits no draft lookup");
    await act(async () => {
      hidden = false;
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
    assert.equal(gameReads.length, 1, "returning does not automatically open the editor");
    assert.equal(offered.isConnected, false, "return cannot reuse earlier protected examples");
    results = document.querySelector('table[aria-label="Opening pattern results"]');
    offered = [...results.querySelectorAll("button")].find(button => button.textContent.trim() === "Add line");
    assert.equal(offered.disabled, false);
    await act(async () => { offered.click(); });
    assert.equal(gameReads[1].dataset, replay.dataset);
    await act(async () => { gameReads[1].resolve(Response.json(replay)); });
    assert.deepEqual(draft, { ...replay.route, dataset: replay.dataset,
      start_at: 4, color: "white", destination: book, source: "game", uncoveredReply: "Nf6" });
    await act(async () => {
      [...results.querySelectorAll('th[scope="row"] > button[aria-expanded]')].find(button => button.textContent.includes("Nf3")).click();
    });
    assert.deepEqual([...document.querySelectorAll('table[aria-label="Pattern move counts"] tbody td')].map(cell => cell.textContent), ["—", "1"]);
    const missed = [...results.querySelectorAll('th[scope="row"] > button[aria-expanded]')]
      .find(button => button.textContent.includes("Nf3"));
    const readsBeforeCollapse = exampleReads;
    await act(async () => { missed.click(); });
    assert.equal(results.querySelector('table[aria-label="Pattern move counts"]'), null);
    assert.equal(exampleReads, readsBeforeCollapse);
  } finally {
    await cleanup();
  }
});

for (const switchBy of ["visibility", "stale report", "stale repertoire page", "mismatched report"]) {
  test(`Opening Patterns reloads dataset-scoped choices after ${switchBy}`, async t => {
    const { OpeningPatterns, document, window, root, cleanup } = await mountFixture();
    const former = "former";
    const replacement = "replacement";
    const books = {
      [former]: { id: "italian", color: "white", example_line: "Previous repertoire" },
      [replacement]: { id: "scotch", color: "white", example_line: "Current repertoire" },
    };
    let dataset = former;
    let hidden = false;
    let releasePage;
    const contextReads = [];
    const catalogReads = [];
    const reportRequests = [];
    let replacementPeriod;
    const stale = () => Response.json({ code: "stale_dataset", error: "Dataset changed." }, { status: 409 });
    const visibility = value => {
      hidden = value;
      document.dispatchEvent(new window.Event("visibilitychange"));
    };
    Object.defineProperty(document, "hidden", { get: () => hidden });
    t.mock.method(globalThis, "fetch", async (path, options) => {
      const request = new URL(path, "http://tempo.test");
      switch (request.pathname) {
        case "/api/context":
          contextReads.push(dataset);
          return Response.json({ dataset });
        case "/api/openings/repertoires": {
          const expected = request.searchParams.get("dataset");
          catalogReads.push(expected);
          const response = () => expected && expected !== dataset ? stale() : Response.json([books[dataset]]);
          if (switchBy === "stale repertoire page" && catalogReads.length === 1) {
            return new Promise(resolve => { releasePage = () => resolve(response()); });
          }
          return response();
        }
        case "/api/openings/patterns": {
          const preparing = options.method === "POST";
          const scope = preparing ? JSON.parse(options.body) : Object.fromEntries(request.searchParams);
          reportRequests.push([scope.dataset, scope.repertoire, preparing]);
          if (!preparing && scope.dataset === replacement) replacementPeriod = scope.days;
          if (scope.dataset !== dataset && switchBy !== "mismatched report") return stale();
          if (scope.dataset === dataset && scope.repertoire !== books[dataset].id) {
            return Response.json({ error: "Unknown repertoire." }, { status: 422 });
          }
          if (preparing) return Response.json({ status: "preparing" });
          return Response.json({ dataset, basis: dataset, games: { state: "ready", evaluated: 1 },
            study: { state: "ready", evaluated: 0 }, rows: [] });
        }
        default:
          assert.fail("Unexpected Opening Patterns request " + request.pathname);
      }
    });
    try {
      t.mock.timers.enable({ apis: ["setTimeout"] });
      await act(async () => { root.render(createElement(OpeningPatterns)); });
      assert.equal(catalogReads.length, 1);
      if (switchBy === "visibility") await act(async () => {
        const period = document.querySelector("select");
        period.querySelector('option[value="7"]').selected = true;
        period.dispatchEvent(new window.Event("change", { bubbles: true }));
        visibility(true);
      });
      dataset = replacement;
      await act(async () => {
        if (switchBy === "visibility") visibility(false);
        else if (switchBy === "stale repertoire page") releasePage();
        else t.mock.timers.tick(2500);
      });
      assert.equal(catalogReads.length, 2,
        `replacement dataset must fetch its own repertoire choices: ${JSON.stringify(reportRequests)}`);
      assert.deepEqual(catalogReads, [former, replacement]);
      assert.deepEqual(contextReads, [former, replacement]);
      assert.equal(replacementPeriod, switchBy === "visibility" ? "7" : "30");
      assert.ok(reportRequests.every(([dataset, repertoire]) => books[dataset].id === repertoire),
        JSON.stringify(reportRequests));
      assert.deepEqual(reportRequests.at(-1), [replacement, books[replacement].id, false]);
      assert.ok(reportRequests.every(([, , post]) => !post));
      const choices = [...document.querySelectorAll("select option")].map(option => option.textContent);
      assert.ok(choices.includes("Current repertoire · white"));
      assert.ok(!choices.includes("Previous repertoire · white"));
    } finally {
      await cleanup();
    }
  });
}

test("Opening Patterns waits for manual retry when context still returns a rejected dataset", async t => {
  const { OpeningPatterns, document, root, cleanup } = await mountFixture();
  const book = { id: "italian", color: "white", example_line: "Previous repertoire" };
  let contextReads = 0;
  let reportReads = 0;
  t.mock.method(globalThis, "fetch", async path => {
    const request = new URL(path, "http://tempo.test");
    switch (request.pathname) {
      case "/api/context":
        contextReads++;
        return Response.json({ dataset: "former" });
      case "/api/openings/repertoires":
        return Response.json([book]);
      case "/api/openings/patterns":
        reportReads++;
        return Response.json({ code: "stale_dataset", error: "Dataset changed." }, { status: 409 });
      default:
        assert.fail("Unexpected Opening Patterns request " + request.pathname);
    }
  });
  try {
    t.mock.timers.enable({ apis: ["setTimeout"] });
    await act(async () => { root.render(createElement(OpeningPatterns)); });
    await act(async () => { t.mock.timers.tick(10_000); });
    assert.equal(contextReads, 2, "rejecting a dataset asks context once without polling repeatedly");
    assert.equal(reportReads, 1, "a rejected dataset cannot schedule another report");
    assert.match(document.querySelector('[role="alert"]').textContent, /Retry/);
    assert.ok(!document.querySelector("main").textContent.includes(book.example_line));
  } finally {
    await cleanup();
  }
});

test("creating from empty Black patterns preserves the chosen color", async t => {
  const { OpeningPatterns, document, window, root, cleanup } = await mountFixture();
  let color;
  t.mock.method(globalThis, "fetch", async path => {
    const { pathname } = new URL(path, "http://tempo.test");
    if (pathname === "/api/context") return Response.json({ dataset: "fixture" });
    assert.equal(pathname, "/api/openings/repertoires");
    return Response.json([]);
  });
  try {
    await act(async () => root.render(createElement(OpeningPatterns, { onCreate: side => { color = side; } })));
    assert.match(document.body.textContent, /No saved openings yet/);
    assert.doesNotMatch(document.body.textContent, /Choose another color/);
    const black = document.querySelector('option[value="black"]');
    await act(async () => {
      black.selected = true;
      black.closest("select").dispatchEvent(new window.Event("change", { bubbles: true }));
    });
    assert.match(document.body.textContent, /No saved repertoire for this color/);
    await act(async () => [...document.querySelectorAll("button")].find(b => b.textContent === "Create a line").click());
    assert.equal(typeof color, "string");
    assert.equal(color, "black");
  } finally { await cleanup(); }
});

for (const stage of ["fetch", "decode", "preparation"]) {
  test(`Opening Patterns limits ${stage} across repeated period changes and remount`, async t => {
    const { OpeningPatterns, document, window, root, cleanup } = await mountFixture();
    t.after(cleanup);
    t.mock.timers.enable({ apis: ["setTimeout"] });
    const held = Promise.withResolvers();
    const reads = [];
    const preparations = [];
    const page = count => ({ dataset: "d", basis: "current", rows: [],
      games: { state: "ready", evaluated: count }, study: { state: "ready", evaluated: 0 } });
    t.mock.method(globalThis, "fetch", async (path, options) => {
      const { pathname, searchParams } = new URL(path, "http://tempo.test");
      if (pathname === "/api/context") return Response.json({ dataset: "d" });
      if (pathname === "/api/openings/repertoires") return Response.json([{ id: "b", color: "white", example_line: "Book" }]);
      assert.equal(pathname, "/api/openings/patterns");
      if (options.method === "POST") {
        preparations.push(options.signal);
        if (stage === "preparation" && preparations.length === 1) return held.promise;
        return Response.json({});
      }
      reads.push({ days: searchParams.get("days"), signal: options.signal });
      if (reads.length === 1 && stage === "fetch") return held.promise;
      if (reads.length === 1 && stage === "decode") return { ok: true, json: () => held.promise };
      return Response.json(page(9));
    });
    const render = key => act(async () => root.render(createElement(OpeningPatterns, { key })));
    await render(1);
    const choose = days => act(async () => {
      const period = document.querySelector("select");
      period.querySelector(`option[value="${days}"]`).selected = true;
      period.dispatchEvent(new window.Event("change", { bubbles: true }));
    });
    if (stage === "preparation") {
      await act(async () => document.querySelector(".prepare-patterns")?.click());
      await act(async () => { t.mock.timers.tick(1000); });
      await act(async () => { t.mock.timers.tick(2500); });
      assert.equal(reads.length, 2, "a timed-out preparation cannot stall disclosure checks");
    }
    for (const days of [7, 30, 90, 30, 7]) await choose(days);
    await render(2);
    await choose(7);
    const periods = () => reads.map(r => Number(r.days));
    if (stage === "preparation") {
      assert.deepEqual(periods(), [30, 30, 7, 30, 90, 30, 7, 30, 7], "preparation never gates report reads");
      assert.equal(preparations[0].aborted, true);
      assert.equal(preparations.length, 1);
      await act(async () => held.resolve(Response.json({})));
    } else {
      assert.equal(reads[0].signal.aborted, true);
      assert.deepEqual(periods(), [30]);
      assert.equal(preparations.length, 0);
      await act(async () => held.resolve(stage === "fetch" ? Response.json(page(1)) : page(1)));
      assert.deepEqual(periods(), [30, 7]);
    }
    assert.equal(preparations.length, stage === "preparation" ? 1 : 0);
    await act(async () => document.querySelector(".prepare-patterns").click());
    assert.equal(preparations.length, stage === "preparation" ? 2 : 1);
    assert.match(document.querySelector("main").textContent, /Games · 9 games evaluated/);
  });
}
