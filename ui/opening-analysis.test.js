import { arrowGeometry } from "./board-fixture.js";
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { readFile } from "node:fs/promises";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { assertBoardStyleBoundary } from "./board-style-contract.js";
import { Chess } from "chess.js";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import {
  decodeContinuation, readContinuation, retainContinuation, settleLineSave, settleReplacement,
} from "./src/opening_continuation.js";

const settleSources = () => act(() => new Promise(resolve => setTimeout(resolve, 140)));

async function analysisModule(component = "opening_analysis") {
  const dir = fileURLToPath(new URL(".", import.meta.url));
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: dir,
    stdin: { contents: `export * from "./src/${component}.jsx";`, resolveDir: dir },
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"], write: false,
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  return module.exports;
}

test("ranked arrow widths stay distinct after Board rounding at every supported limit", async () => {
  const { moveArrows } = await analysisModule("opening_arrows");
  const moves = new Chess().moves({ verbose: true }).map(move => move.from + move.to);
  assert.equal(moves.length, 20);
  const probabilities = Object.fromEntries(moves.map((move, index) => [move, (20 - index) / 210]));
  for (let limit = 1; limit <= 20; limit++) {
    const arrows = moveArrows("maia", { kind: "ready", probabilities }, new Set(moves), "white", limit);
    const widths = arrows.map(arrow => Math.round(arrow.modifiers.lineWidth));
    assert.equal(widths.length, limit);
    assert.equal(new Set(widths).size, limit, `distinct ranks retain distinct widths at limit ${limit}`);
    assert.ok(widths.every((width, index) => width >= 1 && (index === 0 || widths[index - 1] > width)));
  }
  probabilities[moves[1]] = probabilities[moves[0]];
  const tied = moveArrows("maia", { kind: "ready", probabilities }, new Set(moves), "white", 20);
  assert.equal(tied[0].modifiers.lineWidth, tied[1].modifiers.lineWidth, "equal scores retain equal widths");
  assert.ok(Math.round(tied[1].modifiers.lineWidth) > Math.round(tied[2].modifiers.lineWidth));
});

test("mounted Masters results remain available before profile confirmation and while rated Lichess stalls", async t => {
  const { OpeningAnalysis, useOpeningAnalysis } = await analysisModule();
  function Analysis(props) {
    const data = useOpeningAnalysis(props);
    return createElement(OpeningAnalysis, { ...props, data, side: "white" });
  }
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  const paths = [];
  let rated;
  let releaseMasters;
  const masters = new Promise(resolve => { releaseMasters = resolve; });
  const stall = signal => new Promise((_resolve, reject) => {
    signal.addEventListener("abort", () => reject(signal.reason), { once: true });
  });
  t.mock.method(globalThis, "fetch", (path, request) => {
    paths.push(String(path).split("?")[0]);
    if (path === "/api/openings/explorer") {
      rated = request.signal;
      return stall(rated);
    }
    if (path === "/api/openings/engine-moves") {
      assert.deepEqual(JSON.parse(request.body), { fen: new Chess().fen(), move_analysis: true });
      return stall(request.signal);
    }
    if (path === "/api/openings/maia") return Promise.resolve(Response.json({ kind: "unavailable" }));
    if (path === "/api/openings/consistency/disclosure") return Promise.resolve(Response.json({ dataset: "A", disclosure_basis: "open" }));
    if (path === "/api/openings/similar-moves") return Promise.resolve(Response.json({ status: "ranked", moves: [] }));
    return masters;
  });

  try {
    const game = new Chess();
    const props = {
      game, route: { fen: game.fen(), moves: [] }, book: { id: "opening", color: "white" }, next: [],
      onMove: () => {}, onSettings: () => {},
    };
    await act(async () => root.render(createElement(Analysis, props)));
    await settleSources();
    assert.deepEqual(paths, ["/api/openings/engine-moves", "/api/openings/maia", "https://explorer.lichess.org/masters"], "unverified profile cannot request either scoped source");
    const panel = document.querySelector(".opening-analysis");
    assert.match(panel.textContent, /Checking Stockfish/);
    assert.equal(panel.querySelector(".analysis-move-row"), null);
    assert.equal(panel.querySelector(".analysis-candidate-header"), null, "no empty candidate heading");
    assert.ok(panel.querySelector(".analysis-status"));
    await act(async () => releaseMasters(Response.json({ moves: [{ uci: "e2e4", white: 9, draws: 5, black: 2 }] })));
    await act(async () => root.render(createElement(Analysis, { ...props, dataset: "A" })));
    await settleSources();
    assert.deepEqual(paths.slice(3), ["/api/openings/consistency/disclosure", "/api/openings/explorer", "/api/openings/similar-moves"]);
    assert.match(document.body.textContent, /16 games/);
    assert.match(document.body.textContent, /White \/ Draw \/ Black: 56\.3% \/ 31\.3% \/ 12\.5%/);
  } finally {
    await act(async () => root.unmount());
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.document;
    delete globalThis.window;
  }
  assert.equal(rated.aborted, true);
});

test("mounted game shares reject contradictory position outcomes without hiding individual results", async t => {
  const { OpeningAnalysis, useOpeningAnalysis } = await analysisModule();
  function Analysis(props) {
    const data = useOpeningAnalysis(props);
    return createElement(OpeningAnalysis, { ...props, data, side: "white" });
  }
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  const valid = { white: 40, draws: 20, black: 40 };
  // Each move fits individually, and the grand total is large enough. But
  // both moves combined exceed the reported White total.
  const contradictory = { white: 29, draws: 50, black: 21 };
  const moves = [
    { uci: "e2e4", white: 20, draws: 3, black: 7 },
    { uci: "d2d4", white: 10, draws: 2, black: 3 },
  ];
  let ratedAggregate, mastersAggregate;
  let mastersAvailable = true;
  const paths = [];
  t.mock.method(globalThis, "fetch", async path => {
    paths.push(String(path).split("?")[0]);
    if (path === "/api/openings/explorer") return Response.json({ kind: "ready", ...ratedAggregate, moves });
    if (String(path).startsWith("https://explorer.lichess.org/masters?")) {
      return mastersAvailable ? Response.json({ ...mastersAggregate, moves }) : new Response(null, { status: 503 });
    }
    if (path === "/api/openings/engine-moves") return Response.json({ status: "unavailable" });
    if (path === "/api/openings/maia") return Response.json({ kind: "unavailable" });
    throw new Error("Unexpected request " + path);
  });
  try {
    const scenarios = [
      [[], contradictory, valid, ["30 games", "30 games (30.0%)"]],
      [["a3", "a6"], valid, contradictory, ["30 games (30.0%)", "30 games"]],
      [["h3", "h6"], {}, {}, ["30 games", "30 games"]],
      [["b3", "b6"], valid, null, ["30 games (30.0%)"]],
    ];
    for (const [history, rated, masters, expected] of scenarios) {
      ratedAggregate = rated;
      mastersAggregate = masters;
      mastersAvailable = masters !== null;
      const game = new Chess();
      for (const san of history) game.move(san);
      await act(async () => root.render(createElement(Analysis, {
        game, route: { fen: game.fen(), moves: [] }, dataset: "A", next: [],
        onMove: () => {}, onSettings: () => {},
      })));
      await settleSources();
      const row = document.querySelector('button[data-san="e4"]');
      assert.ok(row);
      assert.deepEqual([...row.querySelectorAll(".analysis-result-label")].map(label => label.textContent), expected);
      assert.deepEqual([...row.querySelectorAll(".analysis-result-bar")].map(bar => bar.title),
        Array(expected.length).fill("White / Draw / Black: 66.7% / 10.0% / 23.3%"));
    }
    assert.deepEqual(paths, Array(4).fill(["/api/openings/engine-moves", "/api/openings/maia", "/api/openings/explorer", "https://explorer.lichess.org/masters"]).flat());
  } finally {
    await act(async () => root.unmount());
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.document;
    delete globalThis.window;
  }
});

test("mounted opening analysis retires only the scoped source that rejects the board dataset", async t => {
  const { OpeningBrowser } = await analysisModule("opening_browser");
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  window.HTMLElement.prototype.getBoundingClientRect = () => ({ left: 0, top: 0, width: 500, height: 500 });
  const session = {
    dataset: "A", game: [], gamePly: 0, analysis: { moves: [], ply: 0 },
    selected: { id: "opening", color: "white", example_line: "Saved opening" },
    sources: { stockfish: false, similar: false, maia: false, lichess: false, masters: false },
  };
  const savedBoards = [];
  const arrowPreferences = new Map();
  const globals = {
    window, document, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ getPropertyValue: () => "" }),
    ResizeObserver: class { observe() {} disconnect() {} },
    sessionStorage: {
      getItem: () => JSON.stringify(session),
      setItem: (_key, value) => savedBoards.push(JSON.parse(value)),
    },
    localStorage: { getItem: key => arrowPreferences.get(key) ?? null, setItem: (key, value) => arrowPreferences.set(key, value) },
  };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
  for (const [key, value] of Object.entries(globals)) {
    Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
  }
  let root = createRoot(document.querySelector("main"));
  let ratedDataset = "A";
  let similarDataset = "A";
  const rated = [];
  const similar = [];
  const engine = [];
  const maia = [];
  const masters = [];
  t.mock.method(globalThis, "fetch", async (path, request) => {
    const body = request.body && JSON.parse(request.body);
    if (String(path).startsWith("https://explorer.lichess.org/masters?")) {
      masters.push(path);
      return Response.json({ white: 60, draws: 20, black: 20, moves: [{ uci: "d2d4", white: 9, draws: 5, black: 2 }] });
    }
    switch (path) {
      case "/api/context": return Response.json({ dataset: "A" });
      case "/api/openings/browse": return Response.json({ kind: "page", disclosure_basis: "constant", books: [] });
      case "/api/openings/engine-moves":
        assert.deepEqual(body, { fen: body.fen, move_analysis: true });
        assert.equal(request.headers.Accept, "application/x-ndjson");
        engine.push(body.fen);
        return new Response(JSON.stringify({ status: "evaluated", engine: "Stockfish", depth: 20, lines:
          (body.fen.includes(" b ") ? [["e7e5", -40], ["c7c5", 20], ["e7e6", 20]] :
            [["e2e4", 40], ["d2d4", 20], ["g1f3", 20]]).map(([first_move, white]) =>
              ({ first_move, score: { kind: "centipawns", white } })) }) + "\n",
          { headers: { "Content-Type": "application/x-ndjson" } });
      case "/api/openings/maia":
        maia.push(body);
        return Response.json({ kind: "ready", probabilities: { d2d4: 0.1, e2e4: 0.35, g1f3: 0.55 } });
      case "/api/openings/explorer":
        rated.push(body);
        return Response.json(body.dataset === ratedDataset ? { kind: "ready", white: 250, draws: 50, black: 100, moves: [
          ...(body.fen.includes(" b ") ? [] : [{ uci: "d2d4", white: 100, draws: 20, black: 80 }]),
          { uci: body.fen.includes(" b ") ? "e7e5" : "g1f3", white: 22, draws: 4, black: 6 },
        ] } : { kind: "dataset_changed" });
      case "/api/openings/similar-moves":
        similar.push(body);
        return Response.json(body.dataset === similarDataset ? { status: "ranked", moves: [
          { first_move: body.fen.includes(" b ") ? "e7e5" : "g1f3", distance: 43 },
        ] } : { status: "dataset_changed" });
      default: throw new Error("Unexpected request " + path);
    }
  });
  const button = label => [...document.querySelectorAll("button")].find(button => (button.textContent === label || button.dataset.san === label));
  const frame = () => act(() => new Promise(resolve => requestAnimationFrame(resolve)));
  async function click(label) {
    await act(async () => {
      const target = button(label);
      assert.ok(target && !target.disabled, label);
      target.click();
    });
    await frame();
    await settleSources();
  }
  function arrows() {
    return [...document.querySelectorAll(".cg-shapes g path[filter]")].map(arrowGeometry)
  }
  async function selectArrows(measure) {
    await act(async () => {
      const select = document.querySelector(".opening-move-arrows select");
      const option = [...select.options].find(option => option.value === measure);
      assert.ok(option);
      option.selected = true;
      assert.equal(select.value, measure);
      select.dispatchEvent(new window.Event("change", { bubbles: true }));
    });
    await frame();
  }
  const assertScoped = game => {
    const fen = game.fen();
    assert.deepEqual(rated.at(-1), { dataset: "A", fen });
    assert.deepEqual(similar.at(-1), { dataset: "A", fen, repertoire_id: "opening", color: "white", other_positions: true });
  };
  try {
    await act(async () => root.render(createElement(OpeningBrowser, { sounds: { cancel() {}, play() {} } })));
    const game = new Chess();
    await settleSources();
    assert.ok(savedBoards.length, "the current route still persists");
    assert.ok(savedBoards.every(saved => !Object.hasOwn(saved, "sources")), "legacy source fields are not retained");
    assertScoped(game);
    await frame();
    const panel = document.querySelector(".opening-analysis");
    const header = panel.querySelector(".analysis-candidate-header");
    assert.equal(header.dataset.primarySort, "stockfish");
    assert.deepEqual([...header.children].map(cell => cell.textContent),
      ["Move", "Stockfish ▾", "Δ", "Maia", "Distance", "Lichess rated", "Masters"]);
    assert.equal(panel.querySelector('input[type="checkbox"]'), null);
    assert.doesNotMatch(panel.textContent, /Engine line|Depth 20/);
    const metrics = san => [".analysis-eval-value", ".analysis-loss", ".analysis-maia-value", ".analysis-distance-value"]
      .map(selector => button(san).querySelector(selector).textContent.replace(/^[^:]+: /, ""));
    assert.deepEqual(metrics("d4"), ["+0.20", "−0.20", "10.0%", "—"]);
    assert.deepEqual(metrics("Nf3"), ["+0.20", "−0.20", "55.0%", "43"]);
    assert.deepEqual([...button("d4").querySelectorAll(".analysis-result-label")].map(node => node.textContent),
      ["200 games (50.0%)", "16 games (16.0%)"]);
    assert.equal(button("e4").querySelector(".analysis-result"), null);
    const applicationCss = await readFile(new URL("./src/style.css", import.meta.url), "utf8");
    assertBoardStyleBoundary(applicationCss);
    const renderedLine = document.querySelector(".cg-shapes g path[filter]");
    const outlineReference = renderedLine?.getAttribute("filter");
    assert.match(outlineReference ?? "", /^url\(#tempo-arrow-outline-\d+-above\)$/, "the actual Board outlines the rendered arrow");
    const outlineId = outlineReference.slice(5, -1);
    assert.equal(document.getElementById(outlineId)?.querySelector("feMorphology")?.getAttribute("radius"), ".02");
    const stockfish = arrows();
    assert.equal(stockfish.length, 3);
    await act(async () => {
      window.localStorage.setItem("tempo-v2-analysis-arrow-limit", "1");
      const event = new window.Event("storage");
      event.key = "tempo-v2-analysis-arrow-limit";
      window.dispatchEvent(event);
    });
    await frame();
    assert.equal(arrows().length, 1, "saved limit controls the mounted board");
    assert.equal(arrows()[0].file, stockfish[0].file, "the best-ranked move remains");
    await act(async () => {
      window.localStorage.setItem("tempo-v2-analysis-arrow-limit", "3");
      const event = new window.Event("storage");
      event.key = "tempo-v2-analysis-arrow-limit";
      window.dispatchEvent(event);
    });
    await frame();
    assert.equal(stockfish[0].color, "#4f8a59");
    assert.ok(stockfish[0].width > stockfish[1].width);
    assert.equal(stockfish[1].width, stockfish[2].width, "equal scores have equal widths");
    const hover = async (button, type) => {
      await act(async () => button.dispatchEvent(new window.Event(type, { bubbles: true })));
      await frame();
    };
    const legendColor = () => document.querySelector(".opening-move-arrows label > span").style.backgroundColor;
    assert.equal(legendColor(), "#4f8a59");
    const beforeHover = [engine.length, similar.length, rated.length, maia.length, masters.length];
    await hover(button("e4"), "pointerover");
    assert.equal(arrows().at(-1).color, "#4e7ca8", "hover turns the exact candidate blue");
    assert.equal(arrows().at(-1).file, stockfish[0].file);
    assert.equal(legendColor(), "#4e7ca8");
    assert.match(document.querySelector(".opening-move-arrows").textContent, /Highlighted move/);
    assert.equal(arrows().length, 1, "hover isolates the highlighted move from overlapping arrows");
    assert.deepEqual([engine.length, similar.length, rated.length, maia.length, masters.length], beforeHover);
    await hover(button("e4"), "pointerout");
    assert.equal(legendColor(), "#4f8a59");
    assert.deepEqual(arrows(), stockfish, "leave restores the original ranked arrows");
    await selectArrows("similar");
    assert.deepEqual(arrows().map(arrow => arrow.color), ["#4e7ca8"]);
    await selectArrows("maia");
    const maiaArrows = arrows();
    assert.deepEqual(maiaArrows.map(arrow => arrow.color), Array(3).fill("#8a62a5"));
    assert.equal(maiaArrows[0].file, stockfish[2].file, "highest Maia probability wins");
    assert.ok(maiaArrows[0].width > maiaArrows[1].width);
    await selectArrows("masters");
    assert.deepEqual(arrows().map(arrow => arrow.color), ["#606874"]);
    assert.equal(legendColor(), "#606874");
    await selectArrows("lichess");
    const ratedArrows = arrows();
    assert.deepEqual(ratedArrows.map(arrow => arrow.color), Array(2).fill("#087f83"));
    assert.equal(legendColor(), "#087f83");
    assert.equal(ratedArrows[0].file, maiaArrows[0].file, "higher game score outranks a larger sample");
    assert.ok(ratedArrows[0].width > ratedArrows[1].width);
    await click("Flip board");
    assert.notEqual(arrows()[0].file, ratedArrows[0].file, "arrows follow the board orientation");
    await click("Flip board");
    await selectArrows("off");
    assert.deepEqual(arrows(), []);
    assert.deepEqual([engine.length, similar.length, rated.length, maia.length, masters.length],
      [1, 1, 1, 1, 1], "overlay controls make no requests");
    await selectArrows("lichess");
    await click("Show all legal moves");
    ratedDataset = "B";
    await click("e4");
    game.move("e4");
    assertScoped(game);
    const e5Row = button("e5");
    assert.equal(e5Row.querySelector('[title="Repertoire distance"]').textContent.replace(/^Distance: /, ""), "43", "rated mismatch leaves the verified Similar result visible");
    assert.deepEqual(arrows(), [], "a stale source cannot leave arrows on the next position");
    await selectArrows("stockfish");
    assert.deepEqual(metrics("c5").slice(0, 2), ["+0.20", "−0.60"]);
    const blackArrows = arrows();
    assert.equal(blackArrows.length, 3);
    assert.ok(blackArrows[0].width > blackArrows[1].width, "use the engine's side-to-move order");
    assert.notEqual(blackArrows[0].rank, stockfish[0].rank, "a new position draws its own moves");
    assert.match(document.body.textContent, /profile changed for Lichess rated/);
    assert.doesNotMatch(document.body.textContent, /profile changed for Similar moves/);
    assert.equal(Boolean(button("Retry Lichess rated")), false);

    await click("e5");
    game.move("e5");
    assert.equal(rated.length, 2, "only the rated source stops after its mismatch");
    assert.equal(similar.length, 3);
    assert.equal(similar.at(-1).fen, game.fen());
    assert.equal(engine.at(-1), game.fen(), "independent analysis follows local moves after the mismatch");
    await click("Back to game");
    assert.deepEqual(arrows(), []);
    assert.equal(document.querySelector(".opening-move-arrows"), null);
    await click("Analyze position");
    assert.equal(rated.length, 2, "opening the analysis panel cannot retry the rejected rated source");
    assert.equal(similar.length, 4);

    await act(async () => root.unmount());
    ratedDataset = "A";
    rated.length = 0;
    similar.length = 0;
    root = createRoot(document.querySelector("main"));
    await act(async () => root.render(createElement(OpeningBrowser, { sounds: { cancel() {}, play() {} } })));
    await settleSources();
    await click("Show all legal moves");
    similarDataset = "B";
    await click("e4");
    assert.match(document.body.textContent, /profile changed for Similar moves/);
    assert.doesNotMatch(document.body.textContent, /profile changed for Lichess rated/);
    assert.match(document.querySelector(".analysis-moves").textContent, /32 games.*68\.8%/);
    assert.equal(Boolean(button("Retry Similar moves")), false);
    await click("e5");
    assert.equal(similar.length, 2, "only the Similar source stops after its mismatch");
    assert.equal(rated.length, 3);
    assert.equal(rated.at(-1).fen, game.fen());

    const requestsBeforeExit = [engine.length, similar.length, rated.length, maia.length, masters.length];
    await click("Back to game");
    assert.equal(document.querySelector(".opening-analysis"), null);
    assert.deepEqual([engine.length, similar.length, rated.length, maia.length, masters.length], requestsBeforeExit,
      "leaving analysis does not issue source reads");
    await click("Analyze position");
    assert.ok(document.querySelector(".opening-analysis .analysis-eval-value"));
    assert.equal(engine.length, requestsBeforeExit[0] + 1);
    assert.ok(savedBoards.every(saved => !Object.hasOwn(saved, "sources")));

    await act(async () => root.unmount());
    const { EditOpening } = await analysisModule("edit_opening");
    root = createRoot(document.querySelector("main"));
    const line = { dataset: "A", id: "line", repertoire_id: "opening", name: "Saved line", color: "white",
      start_at: 0, revision: 1, route: { fen: new Chess().fen(), moves: ["e2e4"] } };
    await act(async () => root.render(createElement(EditOpening, { line, sounds: { cancel() {}, play() {} } })));
    await act(async () => document.querySelector('button[aria-label="First position"]').click());
    await settleSources();
    assert.deepEqual(similar.at(-1), { dataset: "A", fen: line.route.fen,
      repertoire_id: "opening", color: "white", other_positions: true });
    assert.match(document.body.textContent, /profile changed/);
    assert.equal(Boolean(button("Retry Similar moves")), false);
    assert.match(document.querySelector(".analysis-moves").textContent, /\+0.40/);
  } finally {
    await act(async () => root.unmount());
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else delete globalThis[key];
    }
  }
});

test("a replacement retains exactly its original continuation across tabs", async () => {
  const { window } = parseHTML("<html></html>");
  const priorStorage = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
  const priorNavigator = Object.getOwnPropertyDescriptor(globalThis, "navigator");
  const storage = new Map();
  const priorEvent = globalThis.Event;
  globalThis.window = window;
  globalThis.Event = window.Event;
  Object.defineProperty(globalThis, "localStorage", { configurable: true, value: {
    getItem: key => storage.get(key), setItem: (key, value) => storage.set(key, value),
    removeItem: key => storage.delete(key),
  } });
  Object.defineProperty(globalThis, "navigator", { configurable: true, value: {
    locks: { request: async (_, callback) => callback() },
  } });
  const original = { dataset: "profile", source: "browser", continuationId: "original",
    moves: ["d2d4", "d7d5", "c2c4"], replacementEntry: { command: { request: "a", dataset: "profile" } } };
  try {
    await retainContinuation(original);
    await assert.rejects(retainContinuation({ ...original, continuationId: "different",
      replacementEntry: { command: { request: "b", dataset: "profile" } }, moves: ["e2e4"] }), /Resume/);
    await settleLineSave("profile", "original", null, true);
    assert.deepEqual(decodeContinuation(readContinuation("profile"), "profile"), original);
    await settleReplacement("profile", "original", "different-receipt", true);
    assert.deepEqual(decodeContinuation(readContinuation("profile"), "profile"), original);
    await settleReplacement("profile", "original", "a", true);
    const replaced = { ...original, replacementEntry: null, replacementSaved: true };
    assert.deepEqual(decodeContinuation(readContinuation("profile"), "profile"), replaced);
    const saved = { ...replaced, saveRequest: { dataset: "profile", request: "exact-save", start_at: 2 } };
    await retainContinuation(saved);
    await assert.rejects(retainContinuation(replaced), /Resume/);
    assert.deepEqual(decodeContinuation(readContinuation("profile"), "profile"), saved);
    assert.equal(readContinuation("other-profile"), undefined);
    await settleLineSave("profile", "original", "older-save", true);
    assert.deepEqual(decodeContinuation(readContinuation("profile"), "profile"), saved);
    await settleLineSave("profile", "original", "exact-save", true);
    assert.equal(readContinuation("profile"), undefined);
  } finally {
    delete globalThis.window;
    globalThis.Event = priorEvent;
    if (priorStorage) Object.defineProperty(globalThis, "localStorage", priorStorage);
    else delete globalThis.localStorage;
    Object.defineProperty(globalThis, "navigator", priorNavigator);
  }
});

test("Stockfish continuation waits for explicit preview, then delivers only the chosen line", t => previewLine(t));
test("mounted Stockfish continuation holds physical requests across remount", t => previewLine(t, true));

async function previewLine(t, hold = false) {
  const { StockfishContinuation } = await analysisModule("stockfish_continuation");
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  const board = new Chess();
  const requests = [];
  const gate = Promise.withResolvers();
  const used = [];
  t.mock.method(globalThis, "fetch", async (path, request) => {
    assert.equal(path, "/api/openings/engine-moves");
    const body = JSON.parse(request.body);
    requests.push(body);
    if (hold && requests.length === 1) await gate.promise;
    return Response.json({ status: "ranked", first_moves: [new Chess(body.fen).moves({ verbose: true })[0].lan] });
  });
  const click = label => act(async () => {
    const button = [...document.querySelectorAll("button")].find(node => node.textContent.trim() === label);
    assert.ok(button, label); button.click();
  });
  try {
    await act(async () => root.render(createElement(StockfishContinuation, { board, onUseLine: moves => used.push(moves) })));
    assert.equal(requests.length, 0);
    await click("Build a line with Stockfish");
    assert.equal(requests.length, 0);
    await click("Preview Stockfish continuation");
    if (hold) {
      for (const key of [1,2]) {
        await act(async () => root.render(createElement(StockfishContinuation, { key, board, onUseLine: moves => used.push(moves) })));
        await click("Build a line with Stockfish");
        await click("Preview Stockfish continuation");
      }
      assert.equal(requests.length, 1, "superseded continuations cannot overlap a held engine delivery");
      await act(async () => gate.resolve());
      assert.equal(requests[1].fen, board.fen());
    }
    assert.equal(requests[0].fen, board.fen());
    assert.equal(used.length, 0);
    await click("Use this continuation");
    assert.equal(used.length, 1);
    assert.equal(used[0].length, requests.length - (hold ? 1 : 0));
  } finally { gate.resolve(); await act(async () => root.unmount()); }
}

test("mounted move analysis publishes incremental depth, sorts by practice turn, and bounds streamed frames", async t => {
  const { OpeningAnalysis, useOpeningAnalysis } = await analysisModule();
  function Analysis(props) {
    return createElement(OpeningAnalysis, { ...props, data: useOpeningAnalysis(props),
      side: props.game.turn() === "w" ? "white" : "black" });
  }
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  let controller, engineCalls = 0;
  t.mock.method(globalThis, "fetch", async path => {
    if (path === "/api/openings/engine-moves") {
      engineCalls++;
      return new Response(new ReadableStream({ start(c) { controller = c; } }),
        { headers: { "content-type": "application/x-ndjson" } });
    }
    if (path === "/api/openings/maia") return Response.json({ kind: "ready", probabilities: { d2d4: .8, e2e4: .2 } });
    return Response.json({ kind: "unavailable" });
  });
  const game = new Chess();
  const chosenMoves = [];
  const highlights = [];
  const props = { game, route: { fen: game.fen(), moves: [] }, book: { id: "book", color: "white" }, next: [],
    onMove: move => chosenMoves.push(move), onHighlight: move => highlights.push(move),
    gapMode: true, selectedMove: "e2e4" };
  const send = (depth, moves) => controller.enqueue(new TextEncoder().encode(JSON.stringify({
    status: "evaluated", depth, lines: moves.map(([first_move, white]) => ({ first_move, score: { kind: "centipawns", white } })),
  }) + "\n"));
  const rows = () => [...document.querySelectorAll(".analysis-move-row")].map(row => row.dataset.san);
  try {
    await act(async () => root.render(createElement(Analysis, props)));
    await settleSources();
    assert.deepEqual(rows(), ["d4", "e4"]);
    await act(async () => send(8, [["e2e4", 50], ["d2d4", 10]]));
    assert.deepEqual(rows(), ["e4", "d4"]);
    assert.match(document.body.textContent, /depth 8\/20.*Analyzing/);
    const candidate = san => document.querySelector(`[data-san="${san}"]`);
    const pointer = (type, san, pointerId = 1, isPrimary = true, pointerType = pointerId === 4 ? "pen" : pointerId === 3 ? "mouse" : "touch") => {
      const event = new window.Event(type, { bubbles: true });
      Object.defineProperties(event, {
        pointerId: { value: pointerId },
        isPrimary: { value: isPrimary },
        pointerType: { value: pointerType },
      });
      candidate(san).dispatchEvent(event);
    };
    const click = (san, pointerId) => {
      const event = new window.Event("click", { bubbles: true });
      Object.defineProperty(event, "detail", { value: 1 });
      if (pointerId !== undefined) Object.defineProperty(event, "pointerId", { value: pointerId });
      candidate(san).dispatchEvent(event);
    };
    await act(async () => pointer("pointerdown", "e4"));
    await act(async () => send(10, [["d2d4", 60], ["e2e4", 20]]));
    assert.deepEqual(rows(), ["d4", "e4"]);
    assert.equal(candidate("e4").getAttribute("aria-pressed"), "true");
    await act(async () => { pointer("pointerup", "d4"); click("d4"); });
    assert.deepEqual(chosenMoves, [], "moving a different candidate under the pointer cannot change selection");
    await act(async () => { pointer("pointerdown", "d4"); pointer("pointerup", "d4"); click("d4"); });
    assert.deepEqual(chosenMoves, ["d2d4"]);
    await act(async () => {
      pointer("pointerdown", "e4");
      pointer("pointerdown", "d4", 2, false);
      pointer("pointerup", "e4");
      click("e4");
    });
    assert.deepEqual(chosenMoves, ["d2d4", "e2e4"], "a second touch cannot replace primary selection");
    await act(async () => {
      pointer("pointerdown", "e4");
      pointer("pointerdown", "d4", 2, false);
      pointer("pointercancel", "d4", 2, false);
      pointer("pointerup", "d4");
      click("d4");
    });
    assert.deepEqual(chosenMoves, ["d2d4", "e2e4"], "cancelling another touch cannot bypass the primary guard");
    await act(async () => {
      pointer("pointerdown", "e4");
      pointer("pointercancel", "e4");
      pointer("pointerdown", "d4");
      pointer("pointerup", "d4");
      click("d4");
    });
    assert.deepEqual(chosenMoves, ["d2d4", "e2e4", "d2d4"], "primary cancellation allows the next selection");
    await act(async () => {
      pointer("pointerdown", "e4", 3);
      pointer("pointerdown", "d4", 4);
      pointer("pointerup", "e4", 3);
      pointer("pointerup", "d4", 4);
      click("e4", 3);
      click("d4", 4);
    });
    assert.deepEqual(chosenMoves, ["d2d4", "e2e4", "d2d4", "e2e4", "d2d4"],
      "each primary mouse or pen contact keeps its own selection");
    await act(async () => {
      pointer("pointerdown", "e4", 3);
      pointer("pointerdown", "d4", 4);
      pointer("pointercancel", "d4", 4);
      pointer("pointerup", "d4", 3);
      click("d4", 3);
    });
    assert.equal(chosenMoves.length, 5, "cancelling the pen cannot bypass the mouse guard");
    await act(async () => {
      pointer("pointerdown", "e4", 3);
      pointer("pointerdown", "d4", 4);
      pointer("pointerup", "d4", 3);
      pointer("pointerup", "d4", 4);
      click("d4", 3);
      pointer("pointercancel", "d4", 4);
    });
    assert.equal(chosenMoves.length, 5, "another release cannot bypass an earlier mouse guard");
    await act(async () => {
      pointer("pointerdown", "e4", 3);
      pointer("pointerdown", "d4", 4);
      pointer("pointerup", "d4", 3);
      pointer("pointerup", "d4", 4);
      click("d4");
      click("d4");
    });
    assert.equal(chosenMoves.length, 5,
      "anonymous clicks after overlapping releases cannot borrow either contact's intent");
    await act(async () => {
      pointer("pointerdown", "d4", 3);
      pointer("pointerup", "d4", 3);
      click("d4");
    });
    assert.equal(chosenMoves.length, 6, "a new single-contact gesture restores the legacy click path");
    await act(async () => {
      pointer("pointerdown", "e4", 3);
      pointer("pointerup", "d4", 3);
      candidate("e4").click();
      click("d4", 3);
    });
    assert.deepEqual(chosenMoves, ["d2d4", "e2e4", "d2d4", "e2e4", "d2d4", "d2d4", "e2e4"],
      "keyboard activation succeeds without consuming the pending pointer guard");
    await act(async () => pointer("focusin", "e4"));
    assert.equal(highlights.at(-1), "e2e4");
    await act(async () => pointer("pointerover", "d4"));
    assert.equal(highlights.at(-1), "d2d4");
    await act(async () => pointer("pointerout", "d4"));
    assert.equal(highlights.at(-1), "e2e4", "leaving a hovered row restores the focused move");
    await act(async () => candidate("e4").click());
    assert.equal(highlights.at(-1), "e2e4", "confirming a row selection retains focus highlighting");
    assert.equal(document.querySelector(".analysis-candidate-header").dataset.primarySort, "stockfish");
    await act(async () => root.render(createElement(Analysis, { ...props, book: null, practiceColor: "black" })));
    await act(async () => send(12, [["e2e4", 70], ["d2d4", 30]]));
    assert.deepEqual(rows(), ["d4", "e4"]);
    assert.equal(document.querySelector(".analysis-candidate-header").dataset.primarySort, "maia");
    assert.match(document.body.textContent, /depth 12\/20/);
    const whiteExplorer = document.querySelector(".analysis-actions a").getAttribute("href");
    assert.equal(new URL(whiteExplorer).searchParams.get("color"), "white");
    await act(async () => controller.close());
    assert.match(document.body.textContent, /depth 12\/20.*interrupted/);
    assert.deepEqual(rows(), ["d4", "e4"]);
    assert.equal(engineCalls, 1);
    const oversized = new TextEncoder().encode(JSON.stringify({
      status: "evaluated", depth: 20, lines: [
        { first_move: "e2e4", score: { kind: "centipawns", white: 200 } },
      ], padding: "é".repeat(33000),
    }) + "\n");
    for (const fragmented of [false, true]) {
      await act(async () => [...document.querySelectorAll("button")].find(button =>
        button.textContent === "Retry Stockfish").click());
      await settleSources();
      if (fragmented) await act(async () => controller.enqueue(oversized.subarray(0, 33001)));
      await act(async () => controller.enqueue(fragmented ? oversized.subarray(33001) : oversized));
      assert.match(document.body.textContent, /Stockfish is unavailable/);
      assert.doesNotMatch(document.body.textContent, /depth 20|\+2\.00/);
    }
    assert.equal(engineCalls, 3);

    const reply = new Chess();
    reply.move("e4");
    await act(async () => root.render(createElement(Analysis, {
      ...props, game: reply, route: { fen: game.fen(), moves: ["e2e4"] }, book: null,
    })));
    const explorer = document.querySelector(".analysis-actions a").getAttribute("href");
    assert.equal(new URL(explorer).searchParams.get("color"), "black");
  } finally {
    await act(async () => root.unmount());
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.document;
    delete globalThis.window;
  }
});

test("visible Maia and Similar moves retry independently until ready and retire stale waits", async t => {
  const { OpeningAnalysis, useOpeningAnalysis } = await analysisModule();
  function Analysis(props) {
    const data = useOpeningAnalysis(props);
    return createElement(OpeningAnalysis, { ...props, data, side: "white" });
  }
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  const game = new Chess();
  const props = { game, route: { fen: game.fen(), moves: [] }, dataset: "A",
    book: { id: "opening", color: "white" }, next: [], onMove() {} };
  let human = 0, similar = 0, others = 0;
  t.mock.method(globalThis, "fetch", async path => {
    if (path === "/api/openings/maia") {
      human++;
      if (human === 2) throw new TypeError("offline");
      if (human === 6) return Response.json({ kind: "ready", probabilities: { e2e4: 1 } });
      return Response.json({ kind: "busy" });
    }
    if (path === "/api/openings/consistency/disclosure") return Response.json({ dataset: props.dataset, disclosure_basis: "open" });
    if (path === "/api/openings/similar-moves") {
      similar++;
      if (similar === 1) return Response.json({}, { status: 503 });
      if (similar === 2) return Response.json({ status: "unavailable" });
      if (similar === 3) return Response.json({ status: "ranked", moves: [] });
      if (similar === 4) return Response.json({ status: "withheld" });
      return Response.json({}, { status: 413 });
    }
    others++;
    return Response.json({}, { status: 503 });
  });
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const tick = ms => act(async () => t.mock.timers.tick(ms));
  const show = async () => {
    await act(async () => root.render(createElement(Analysis, { ...props })));
    await tick(110);
  };
  try {
    await show();
    assert.match(document.body.textContent, /Maia is busy. Retrying automatically/);
    for (const [i, delay] of [1000, 2000, 4000, 8000, 8000].entries()) {
      await tick(delay - 1);
      assert.equal(human, i + 1);
      await tick(1);
      assert.equal(human, i + 2);
      assert.equal(similar, Math.min(3, i + 2));
    }
    assert.match(document.body.textContent, /Maia ready/);
    assert.match(document.body.textContent, /Similar moves ready/);
    await tick(30000);
    assert.deepEqual([human, similar, others], [6, 3, 3]);
    props.game = new Chess();
    props.game.move("e4");
    props.route = { fen: game.fen(), moves: ["e4"] };
    await show();
    assert.match(document.body.textContent, /Saved replies are hidden/);
    await tick(1000);
    assert.deepEqual([human, similar], [8, 4]);
    props.dataset = "B";
    await show();
    await tick(1000);
    assert.equal(similar, 5, "permanent rejection does not loop");
    document.hidden = true;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    await tick(30000);
    assert.equal(human, 8);
    document.hidden = false;
    await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    await tick(110);
    assert.equal(human, 9);
  } finally {
    await act(async () => root.unmount());
  }
  await tick(30000);
  assert.equal(human, 9);
});

test("mounted analysis retains physical provider slots across remounts", async t => {
  const { useOpeningAnalysis } = await analysisModule();
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT:true });
  const root = createRoot(document.querySelector("main"));
  const game = new Chess();
  const props = { game, route:{fen:game.fen(),moves:[]}, dataset:"A",
    book:{id:"opening",color:"white"}, next:[], onScopedDatasetChanged() {} };
  function Consumer() {
    useOpeningAnalysis(props);
    return null;
  }
  const gates = new Map(["engine-moves","maia","masters","explorer","similar-moves"]
    .map(name => [name, Promise.withResolvers()]));
  const signals = new Map([...gates.keys()].map(name => [name, []]));
  const counts = () => Object.fromEntries([...signals].map(([name,calls]) => [name,calls.length]));
  const expected = n => Object.fromEntries([...signals.keys()].map(name => [name,n]));
  t.mock.method(globalThis, "fetch", async (path, options) => {
    const name = new URL(path, "http://tempo.test").pathname.split("/").pop();
    if (name === "disclosure") return Response.json({dataset:"A", disclosure_basis:"open"});
    const calls = signals.get(name);
    calls.push(options.signal);
    if (calls.length === 1) await gates.get(name).promise;
    return Response.json({kind:"ready",status:"ranked", moves:[], probabilities:{}});
  });
  try {
    for (let key = 0; key < 3; key++) {
      await act(async () => root.render(createElement(Consumer, {key})));
      await settleSources();
      if (!key) assert.deepEqual(counts(), expected(1));
    }
    assert.deepEqual(counts(), expected(1), "an analysis remount cannot overlap unresolved sources");
    for (const calls of signals.values()) assert.equal(calls[0].aborted, true);
    await act(async () => gates.get("maia").resolve());
    assert.deepEqual(counts(), { ...expected(1), maia:2 }, "independent source progresses");
    await act(async () => { for (const gate of gates.values()) gate.resolve(); });
    assert.deepEqual(counts(), expected(2), "only the current mount resumes");
  } finally {
    await act(async () => root.unmount());
    for (const gate of gates.values()) gate.resolve();
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.document;
    delete globalThis.window;
  }
});

for (const reason of ["HTTP error", "unexpected type", "late Stockfish", "late Masters",
  "interrupted Stockfish", "interrupted Masters"]) {
  test("mounted analysis holds the discarded response through cancellation for " + reason, async t => {
    const { useOpeningAnalysis } = await analysisModule();
    const { document, window } = parseHTML("<html><body><main></main></body></html>");
    Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT:true });
    const root = createRoot(document.querySelector("main"));
    const game = new Chess();
    const masters = reason.endsWith("Masters");
    const late = reason.startsWith("late");
    const headers = Promise.withResolvers(), cleanup = Promise.withResolvers();
    let calls = 0, cancelled = 0, pending = 0, peak = 0, retry, stream;
    function Consumer() {
      const { sources } = useOpeningAnalysis({ game, route:{fen:game.fen(),moves:[]} });
      retry = (masters ? sources.masters : sources.stockfish).retry;
      return null;
    }
    t.mock.method(globalThis, "fetch", async path => {
      const route = new URL(path, "http://tempo.test").pathname;
      if (route !== (masters ? "/masters" : "/api/openings/engine-moves")) {
        return Response.json({kind:"ready",status:"ranked", moves:[], probabilities:{}});
      }
      calls++;
      peak = Math.max(peak, ++pending);
      if (calls > 1) {
        pending--;
        return Response.json({white:0,draws:0,black:0,moves:[]});
      }
      if (late) await headers.promise;
      return new Response(new ReadableStream({
        start(controller) { stream = controller; },
        async cancel() { cancelled++; await cleanup.promise; pending--; },
      }), { status:reason === "HTTP error" ? 503 : 200,
        headers:{"Content-Type":reason.endsWith("Stockfish") ? "application/x-ndjson" : "application/json"} });
    });
    try {
      await act(async () => root.render(createElement(Consumer)));
      await settleSources();
      assert.equal(calls, 1);
      await act(async () => retry());
      await act(async () => headers.resolve());
      await settleSources();
      assert.deepEqual({calls,cancelled,pending,peak}, {calls:1,cancelled:1,pending:1,peak:1});
      await act(async () => cleanup.resolve());
      assert.deepEqual({calls,pending,peak}, {calls:2,pending:0,peak:1});
    } finally {
      await act(async () => root.unmount());
      headers.resolve();
      cleanup.resolve();
      if (!cancelled) stream?.close();
      delete globalThis.IS_REACT_ACT_ENVIRONMENT;
      delete globalThis.document;
      delete globalThis.window;
    }
  });
}
