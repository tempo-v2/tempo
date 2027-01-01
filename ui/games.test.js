import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { Chess } from "chess.js";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { installBoardGeometry, pressBoardKey } from "./board-fixture.js";
import { fitsGameUploadBody } from "./src/game-upload-journal.js";

test("Games upload preflight counts the exact encoded JSON envelope", () => {
  const input = { dataset: "archive", request: "aaaaaaaa-0000-4000-8000-000000000006", username: "Learner" };
  for (const pgn of ["1. e4 *", '"\\\b\t\n\r\f\0\v\u001f', "♔é🙂"]) {
    const command = { ...input, pgn };
    const bytes = new Blob([JSON.stringify(command)]).size;
    assert.equal(fitsGameUploadBody(command, bytes), true);
    assert.equal(fitsGameUploadBody(command, bytes - 1), false);
  }
});

async function gamesComponent(name = "Games") {
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: fileURLToPath(new URL(".", import.meta.url)),
    stdin: { contents: 'export * from "./src/games.jsx"; export * from "./src/tactical_trends.jsx";',
      resolveDir: fileURLToPath(new URL(".", import.meta.url)) },
    bundle: true,
    platform: "node",
    format: "cjs",
    external: ["react", "react-dom"],
    loader: { ".svg": "dataurl" },
    write: false,
  });
  const module = { exports: {} };
  const load = new Function("require", "module", "exports", bundle.text);
  load(createRequire(import.meta.url), module, module.exports);
  return module.exports[name];
}

test("mounted Games keeps archive browsing independent of Runner job status", exerciseArchive);
test("mounted Games holds the physical job status read across visibility changes", t => exerciseArchive(t, true));

test("mounted Games retains the archive delivery across remounts", t => exerciseArchive(t, false, true));

async function exerciseArchive(t, holdJobs = false, holdArchive = false) {
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  t.after(installBoardGeometry(window));
  window.matchMedia = () => ({ matches: true });
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  globalThis.requestAnimationFrame = callback => setTimeout(callback, 0);
  globalThis.cancelAnimationFrame = clearTimeout;
  const root = createRoot(document.querySelector("main"));
  try {
    const Games = await gamesComponent();
    t.mock.timers.enable({ apis: ["setTimeout"] });
    const archiveRequests = [];
    const holdPage = Promise.withResolvers();
    let game = { id: "first-game", white: "Learner", black: "Opponent", played_on: "2026.11.01",
      learner_color: "white", dataset: "profile", route: { fen: "", moves: ["e2e4"] } };
    const loadedGames = Array.from({ length: 20 }, (_, index) => {
      const number = String(index + 1).padStart(2, "0");
      return { ...game, id: "loaded-" + number, white: "Fixture " + number };
    });
    let basis = "archive-version";
    const job = {
      id: 1, provider: "archive", operation: "scan", status: "running",
      added: 0, existing: 0, rejected: 0, found: 0, error: null,
    };
    const jobReplies = [[job], [{ ...job, status: "done", added: 3 }], { invalid: true }, [null]];
    let jobsReads = 0;
    let jobDeliveries = 0;
    const heldJobs = Promise.withResolvers();
    let networkDeliveries = 0;
    const threatRequests = [];
    t.mock.method(globalThis, "fetch", async (path, options) => {
      networkDeliveries += 1;
      const request = new URL(path, "http://tempo.test");
      switch (request.pathname) {
        case "/api/context": return Response.json({ dataset: "profile" });
        case "/api/games/jobs":
          jobDeliveries += 1;
          if (holdJobs && jobDeliveries === 1) await heldJobs.promise;
          return jobsReads < jobReplies.length
            ? Response.json(jobReplies[jobsReads++])
            : Response.json({ code: "view_unavailable" }, { status: 503 });
        case "/api/games": {
          archiveRequests.push(request.search);
          if (holdArchive && archiveRequests.length === 1) {
            return { ok: true, status: 200, headers:new Headers({"x-tempo-archive-basis":basis}), json: () => holdPage.promise };
          }
          const headers = { "x-tempo-archive-basis": basis };
          return request.searchParams.get("known_basis") === basis
            ? new Response(null, { status: 204, headers })
            : Response.json([game, ...loadedGames], { headers });
        }
        case "/api/games/archive/accepted-game":
          return Response.json({ ...game, learner_color: "white", dataset: "profile",
            route: { fen: "", moves: ["e2e4"] } });
        case "/api/games/archive/accepted-game/repertoires":
          return Response.json({ game: game.id, learner_color: "white", choices: [], more: false });
        case "/api/analysis/threat":
          threatRequests.push(JSON.parse(options.body));
          return Response.json({ status: "unavailable" });
        case "/api/openings/engine-moves":
        case "/api/openings/maia":
          return Response.json({ kind: "unavailable", status: "unavailable" });
        default: assert.fail("Unexpected Games read " + path);
      }
    });
    const archivedGame = () => document.querySelector('table[aria-label="Game archive"] button[aria-pressed]')?.textContent;
    const scanStatus = () => document.querySelector('[role="status"]')?.textContent;
    const advance = milliseconds => act(async () => { t.mock.timers.tick(milliseconds); });

    await act(async () => { root.render(createElement(Games, { sounds: { cancel() {}, play() {} } })); });
    if (holdArchive) {
      try {
        for (const key of ["a","b"]) await act(async () => {
          root.render(createElement(Games, { key, sounds: {cancel(){},play(){}} }));
        });
        assert.equal(archiveRequests.length, 1, "unsettled page decoder outlives the previous Games mount");
        assert.equal(jobDeliveries, 3, "job status remains independent");
        await act(async () => holdPage.resolve([{ ...game, white:"Retired" }]));
        assert.deepEqual(archiveRequests, ["",""]);
        assert.equal(archivedGame(), "Learner vs Opponent");
      } finally { holdPage.resolve([]); }
      return;
    }
    assert.equal(archivedGame(), "Learner vs Opponent");
    if (holdJobs) {
      for (const hidden of [true, false, true, false]) {
        await act(async () => {
          document.hidden = hidden;
          document.dispatchEvent(new window.Event("visibilitychange"));
        });
        await advance(1);
      }
      assert.equal(jobDeliveries, 1, "an aborted header wait still holds its slot");
      assert.equal(archivedGame(), "Learner vs Opponent");
      await act(async () => heldJobs.resolve());
      assert.equal(jobDeliveries, 2);
      assert.match(scanStatus(), /3 new|3 added|Added 3|3 games/);
      return;
    }
    assert.match(scanStatus(), /Scanning archive/);
    assert.deepEqual(archiveRequests, [""]);

    const archiveTable = document.querySelector('table[aria-label="Game archive"]');
    const archiveRegion = document.querySelector('[aria-label="Game details"]');
    const tasks = [...archiveRegion.querySelectorAll("summary, table")];
    assert.equal(tasks[0].textContent, "Import games", "import is reachable before paging the archive");
    assert.ok(tasks.includes(archiveTable));
    const archivePages = document.querySelector('nav[aria-label="Game archive pages"]');
    const sortGame = archiveTable.querySelector("thead button");
    const nextPage = [...archivePages.querySelectorAll("button")].find(button => button.textContent === "Next");
    const deliveriesBeforeTableActions = networkDeliveries;
    await act(async () => sortGame.click());
    assert.equal(archivedGame(), "Fixture 01 vs Opponent");
    await act(async () => nextPage.click());
    assert.equal(archivedGame(), "Learner vs Opponent");
    await act(async () => sortGame.click());
    assert.equal(archivedGame(), "Learner vs Opponent");
    assert.deepEqual(archiveRequests, [""], "table sorting and paging use only loaded rows");
    assert.equal(networkDeliveries, deliveriesBeforeTableActions);

    await advance(2000);
    assert.equal(scanStatus(), "Archive scan complete · 3 games scanned");
    assert.deepEqual(archiveRequests, [""], "Runner progress cannot refresh the archive");

    await advance(2000);
    assert.equal(jobsReads, 3);
    assert.equal(scanStatus(), "Archive scan complete · 3 games scanned");
    assert.equal(archivedGame(), "Learner vs Opponent");
    assert.match(document.querySelector('[role="alert"]').textContent, /incomplete game job status/);
    assert.deepEqual(archiveRequests, [""]);

    await advance(1000);
    assert.deepEqual(archiveRequests, ["", "?known_basis=archive-version"]);
    await advance(1000);
    assert.equal(jobsReads, 4);
    assert.equal(scanStatus(), "Archive scan complete · 3 games scanned");
    assert.equal(archivedGame(), "Learner vs Opponent");

    basis = "changed-archive-version";
    game = { ...game, id: "accepted-game", white: "New learner" };
    await advance(2000);
    await advance(2000);
    assert.deepEqual(archiveRequests, ["", "?known_basis=archive-version", "?known_basis=archive-version"]);
    assert.equal(archivedGame(), "New learner vs Opponent");
    assert.equal(scanStatus(), "Archive scan complete · 3 games scanned");
    const archiveButton = document.querySelector('table[aria-label="Game archive"] button[aria-pressed]');
    await act(async () => archiveButton.click());
    const button = label => [...document.querySelectorAll("button")].find(item => item.textContent === label);
    assert.deepEqual(threatRequests, []);
    await act(async () => pressBoardKey(window, document.querySelector(".board-display"), "x"));
    await advance(140);
    assert.equal(threatRequests.length, 1);
    assert.match(threatRequests[0].fen, /^[^ ]+ [wb] /);
    assert.ok(button("Retry threat"));
    await act(async () => button("Analyze position").click());
    const deliveriesWhileHidden = [jobDeliveries, archiveRequests.length];
    await advance(10000);
    assert.deepEqual([jobDeliveries, archiveRequests.length], deliveriesWhileHidden);
    await act(async () => button("Back to game").click());
    assert.ok(button("Analyze position"));
    assert.ok(jobDeliveries > deliveriesWhileHidden[0]);
  } finally {
    await act(async () => { root.unmount(); });
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.window;
    delete globalThis.document;
    delete globalThis.requestAnimationFrame;
    delete globalThis.cancelAnimationFrame;
  }
}

test("mounted Games requests a new replay threat independently of its automatic Stockfish review", async t => {
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  t.after(installBoardGeometry(window));
  window.matchMedia = () => ({ matches: true });
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  globalThis.requestAnimationFrame = callback => setTimeout(callback, 0);
  globalThis.cancelAnimationFrame = clearTimeout;
  const root = createRoot(document.querySelector("main"));
  const game = { id: "reviewed-game", white: "Learner", black: "Opponent", played_on: "2026.11.01",
    learner_color: "white", dataset: "archive", route: { fen: "", moves: ["e2e4", "e7e5", "g1f3"] } };
  const repertoire = { id: "white-repertoire", color: "white", example_line: "Open Game" };
  const threats = [];
  const stockfish = [];
  const handoffs = [];
  let activeDataset = "archive";
  t.mock.method(globalThis, "fetch", async (path, options) => {
    switch (new URL(path, "http://tempo.test").pathname) {
      case "/api/context": return Response.json({ dataset: activeDataset });
      case "/api/openings/pgn": {
        const body = JSON.parse(options.body);
        if (body.pgn === "2... d6 3. d4") {
          const anchor = new Chess();
          for (const move of ["e4", "c5", "Nf3"]) anchor.move(move);
          return Response.json({ main: { fen: anchor.fen(), moves: ["d7d6", "d2d4"] }, variations: [] });
        }
        return Response.json({ main: { fen: "", moves: ["e2e4", "c7c5", "g1f3"] }, variations: [{ fen: "", moves: ["e2e4", "e7e5", "f1c4"] }] });
      }
      case "/api/games": return Response.json([game], { headers: { "x-tempo-archive-basis": "replay" } });
      case "/api/games/jobs": return Response.json([]);
      case "/api/games/archive/reviewed-game": return Response.json(game);
      case "/api/games/archive/reviewed-game/repertoires":
        return Response.json({ game: game.id, learner_color: "white", choices: [repertoire], more: false });
      case "/api/games/archive/reviewed-game/opening-review/white-repertoire":
        return Response.json({ game: game.id, repertoire: repertoire.id, basis: "a".repeat(64),
          outcome: "departure", color: "white", ply: 2, move_number: 2, played: "Nf3", prepared: ["Bc4"] });
      case "/api/openings/engine-moves":
        return new Promise(resolve => stockfish.push({ body: JSON.parse(options.body), signal: options.signal, resolve }));
      case "/api/analysis/threat":
        threats.push(JSON.parse(options.body));
        return Response.json({ status: "unavailable" });
      default:
        assert.fail("Unexpected Games request " + path);
    }
  });
  try {
    const Games = await gamesComponent();
    t.mock.timers.enable({ apis: ["setTimeout"] });
    const advance = milliseconds => act(async () => { t.mock.timers.tick(milliseconds); });
    const button = label => [...document.querySelectorAll("button")]
      .find(item => (item.getAttribute("aria-label") ?? item.textContent) === label);
    async function click(label) {
      assert.ok(button(label), label);
      await act(async () => button(label).click());
    }
    await act(async () => root.render(createElement(Games, { sounds: { cancel() {}, play() {} }, addOpening: route => handoffs.push(route) })));
    await click("Learner vs Opponent");
    await act(async () => pressBoardKey(window, document.querySelector(".board-display"), "x"));
    await advance(140);
    const position = new Chess();
    const initialFen = position.fen();
    assert.deepEqual(threats, [{ fen: initialFen }]);
    position.move("e4");
    position.move("e5");
    const reviewFen = position.fen();
    await click("Analyze your move with Stockfish");
    assert.equal(document.querySelector(".board-display").dataset.fen, reviewFen);
    await advance(140);
    assert.deepEqual(stockfish.map(entry => entry.body), [{ fen: reviewFen, move_analysis: true }]);
    await act(async () => pressBoardKey(window, document.querySelector(".board-display"), "x"));
    await advance(140);
    assert.deepEqual(threats, [{ fen: initialFen }, { fen: reviewFen }], "ordinary analysis cannot block the explicit threat request");
    await act(async () => stockfish[0].resolve(Response.json({ status: "unavailable" })));
    await advance(140);
    assert.deepEqual(threats, [{ fen: initialFen }, { fen: reviewFen }], "an unavailable result cannot restart the threat");
    await click("First position");
    await advance(140);
    assert.equal(stockfish.length, 2);
    await click("Next move");
    assert.equal(stockfish[1].signal.aborted, true);
    await act(async () => stockfish[1].resolve(Response.json({ status: "unavailable" })));
    await advance(140);
    assert.equal(stockfish.length, 3, "only the current position receives the next analysis request");
    assert.equal(stockfish[2].body.fen, new Chess().move("e4").after);
    await act(async () => document.querySelector(".analysis-pgn a").click());
    await act(async () => {
      document.hidden = true;
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
    assert.equal(document.querySelector(".analysis-pgn textarea"), null);
    await act(async () => {
      document.hidden = false;
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
    assert.ok(document.querySelector(".analysis-pgn textarea"), "same-profile analysis restores its paste field");
    await act(async () => {
      const textarea = document.querySelector(".analysis-pgn textarea");
      textarea.value = "1. e4 c5 (1... e5 2. Bc4) 2. Nf3";
      textarea.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    await click("Import PGN branches");
    await act(async () => document.querySelector(".analysis-pgn a").click());
    await act(async () => {
      const textarea = document.querySelector(".analysis-pgn textarea");
      textarea.value = "2... d6 3. d4";
      textarea.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    await click("Import PGN branches");
    await click("Add analysis line to repertoire");
    assert.deepEqual(handoffs[0].moves, ["e2e4", "c7c5", "g1f3", "d7d6", "d2d4"]);
    assert.equal(handoffs[0].start_at, 1, "the rewound PGN anchor owns the handoff");
    assert.deepEqual(handoffs[0].destination, repertoire, "ordinary game authoring keeps its selected repertoire");
    assert.equal(handoffs[0].color, game.learner_color);
    assert.deepEqual(handoffs[0].variations, [["e2e4", "e7e5", "f1c4"]]);
    await act(async () => {
      document.hidden = true;
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
    activeDataset = "different";
    await act(async () => {
      document.hidden = false;
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
    assert.equal(document.querySelector(".analysis-pgn textarea"), null);
    assert.equal(button("Add analysis line to repertoire"), undefined);
    assert.match(document.body.textContent, /Tempo profile changed/);
  } finally {
    await act(async () => { root.unmount(); });
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.window;
    delete globalThis.document;
    delete globalThis.requestAnimationFrame;
    delete globalThis.cancelAnimationFrame;
  }
});

test("mounted Games journals an upload across reload independently of an unconfirmed archive scan", async t => {
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  const entries = new Map();
  let denied = false;
  const indexedDB = { open() {
    const opening = {};
    queueMicrotask(() => {
      if (denied) {
        opening.error = new Error("storage denied");
        opening.onerror();
        return;
      }
      opening.result = {
        close() {},
        transaction() {
          const transaction = { objectStore() {
            return {
              get(key) {
                const lookup = {};
                queueMicrotask(() => {
                  lookup.result = structuredClone(entries.get(key));
                  lookup.onsuccess();
                  transaction.oncomplete();
                });
                return lookup;
              },
              add(value, key) {
                assert.equal(entries.has(key), false);
                entries.set(key, structuredClone(value));
              },
              delete(key) { entries.delete(key); },
            };
          }};
          return transaction;
        },
      };
      opening.onsuccess();
    });
    return opening;
  }};
  Object.assign(globalThis, { document, window, indexedDB, IS_REACT_ACT_ENVIRONMENT: true });
  const firstHost = document.querySelector("main");
  const firstRoot = createRoot(firstHost);
  let host = firstHost;
  let root = firstRoot;
  let release;
  const response = new Promise(resolve => { release = resolve; });
  const sent = [];
  let scans = 0;
  let scanSignal;
  let dataset = "games-a";
  let uploadFailure;
  t.mock.method(globalThis, "fetch", async (path, options) => {
    switch (new URL(path, "http://tempo.test").pathname) {
      case "/api/context": return Response.json({ dataset });
      case "/api/games": return Response.json([], { headers: { "x-tempo-archive-basis": "empty" } });
      case "/api/games/jobs":
        if (options.method !== "POST") return Response.json([]);
        assert.deepEqual(JSON.parse(options.body), { provider: "archive", operation: "scan" });
        if (++scans === 1) {
          scanSignal = options.signal;
          return new Promise(() => {});
        }
        return Response.json({ id: 31 });
      case "/api/games/uploads": {
        const command = JSON.parse(options.body);
        assert.deepEqual(entries.get(command.dataset), command, "upload starts after the journal commits");
        sent.push(command);
        if (sent.length === 1) return response;
        if (uploadFailure) return Response.json(uploadFailure, { status: uploadFailure.status ?? 409 });
        return Response.json({ id: 1, dataset: command.dataset, request: command.request });
      }
      default: assert.fail("Unexpected Games request " + path);
    }
  });
  const form = () => host.querySelector("form");
  const submit = () => act(async () => {
    form().dispatchEvent(new window.Event("submit", { bubbles: true, cancelable: true }));
  });
  const restore = () => act(async () => {
    form().closest("details").open = true;
    form().closest("details").dispatchEvent(new window.Event("toggle"));
  });
  const fill = (pgn, username = "Learner") => act(async () => {
    for (const [field, value] of [[form().querySelector("input"), username], [form().querySelector("textarea"), pgn]]) {
      field.value = value;
      field.dispatchEvent(new window.Event("input", { bubbles: true }));
    }
  });
  const pgn = '[White "Learner"]\n\n1. e4 *';
  try {
    const Games = await gamesComponent();
    t.mock.timers.enable({ apis: ["setTimeout"] });
    await act(async () => root.render(createElement(Games)));
    const scan = () => [...firstHost.querySelectorAll("button")].find(button => button.textContent === "Scan archive");
    await act(async () => scan().click());
    assert.equal(scans, 1);
    assert.equal(scan().disabled, true);
    assert.equal(form().querySelector("textarea").hasAttribute("readonly"), false);
    assert.equal(form().querySelector('button.primary').disabled, false);
    await fill(pgn);
    await submit();
    assert.equal(sent.length, 1);
    assert.equal(sent[0].pgn, pgn);
    await act(async () => { t.mock.timers.tick(5000); });
    assert.equal(scanSignal.aborted, true);
    assert.equal(scan().disabled, false);
    assert.match(firstHost.querySelector('[role="alert"]').textContent, /check recent jobs/i);
    assert.equal(form().querySelector('button.primary').disabled, true, "the scan timeout does not clear the upload's pending state");
    await act(async () => scan().click());
    assert.equal(scans, 2);
    assert.equal(firstHost.querySelector('[role="alert"]'), null);

    const secondHost = document.createElement("main");
    document.body.append(secondHost);
    host = secondHost;
    root = createRoot(secondHost);
    await act(async () => root.render(createElement(Games)));
    await restore();
    assert.equal(form().querySelector("textarea").value, pgn);
    dataset = "games-b";
    await submit();
    assert.equal(sent.length, 1);
    assert.match(document.querySelector('[role="alert"]').textContent, /dataset changed/);
    assert.equal(form().querySelector("textarea").value, "");
    assert.equal(form().querySelector("textarea").hasAttribute("readonly"), false);
    assert.deepEqual(entries.get("games-a"), sent[0]);

    dataset = "games-a";
    await restore();
    assert.equal(form().querySelector("textarea").value, pgn);
    denied = true;
    await submit();
    assert.equal(sent.length, 1);
    assert.match(document.querySelector('[role="alert"]').textContent, /saved games upload/);
    denied = false;
    await submit();
    assert.deepEqual(sent, [sent[0], sent[0]]);
    assert.equal(entries.size, 0);
    assert.equal(form().querySelector("input").value, "");
    assert.equal(form().querySelector("textarea").value, "");
    await submit();
    assert.equal(sent.length, 2, "a second submit after receipt cannot create a duplicate");

    await act(async () => release(Response.json({ code: "staging_unavailable" }, { status: 503 })));
    host = firstHost;
    assert.equal(form().querySelector("textarea").value, pgn);
    await submit();
    assert.deepEqual(sent, [sent[0], sent[0], sent[0]], "the live first tab retries its displayed identity after the second tab clears the journal");
    assert.equal(entries.size, 0);
    host = secondHost;

    await fill(pgn);
    uploadFailure = { code: "game_dataset_changed", error: "The games dataset changed." };
    await submit();
    assert.equal(sent.length, 4);
    assert.deepEqual(entries.get("games-a"), sent[3], "a stale dataset response preserves the old dataset's exact intent");
    assert.equal(form().querySelector("textarea").hasAttribute("readonly"), false);
    dataset = "games-b";
    await restore();
    await fill(pgn);
    for (const rejected of [
      { status: 413, error: "Request too large." },
      { status: 422, error: "Request validation failed." },
      { status: 400, code: "game_upload_identity_required", error: "Reload Tempo before uploading games." },
    ]) {
      uploadFailure = rejected;
      await submit();
      assert.deepEqual(entries.get("games-b"), sent[4], "a rejected delivery cannot disprove earlier acceptance");
      assert.deepEqual(sent.at(-1), sent[4]);
      assert.equal(form().querySelector("button").textContent, "Retry PGN import");
    }
    uploadFailure = { code: "game_upload_conflict", error: "The upload identity already belongs to another PGN." };
    await submit();
    assert.equal(sent.length, 8);
    assert.equal(sent[4].dataset, "games-b");
    assert.deepEqual(sent.at(-1), sent[4]);
    assert.equal(entries.has("games-b"), false);
    assert.equal(form().querySelector("textarea").value, pgn);
    assert.equal(form().querySelector("textarea").hasAttribute("readonly"), false);
    assert.match(host.querySelector('[role="alert"]').textContent, /another PGN/);

    const invalid = { dataset, request: "aaaaaaaa-0000-4000-8000-000000000006", username: "\uFEFFLearner", pgn };
    entries.set(dataset, invalid);
    await restore();
    assert.equal(form().querySelector("input").value, invalid.username);
    const refusal = { status: 422, code: "game_upload_payload_rejected", dataset, error: "Enter a valid PGN player name." };
    uploadFailure = { ...refusal, request: "aaaaaaaa-0000-4000-8000-000000000007" };
    await submit();
    assert.deepEqual(entries.get(dataset), invalid, "a refusal for another request leaves exact intent pending");
    uploadFailure = { ...refusal, request: invalid.request };
    await submit();
    assert.deepEqual(sent.slice(-2), [invalid, invalid]);
    assert.equal(entries.has(dataset), false);
    assert.equal(form().querySelector("input").hasAttribute("readonly"), false);
    assert.equal(form().querySelector("textarea").value, pgn);
    assert.match(host.querySelector('[role="alert"]').textContent, /valid PGN player name/);

    uploadFailure = undefined;
    await fill("1. e4 \uD800 *");
    await submit();
    assert.equal(sent.at(-1).request, invalid.request, "a malformed new body is never journaled or sent");
    assert.equal(entries.has(dataset), false);
    await fill(pgn, "\uFEFFLearner ");
    await submit();
    assert.equal(sent.at(-1).username, "Learner");
    assert.notEqual(sent.at(-1).request, invalid.request);
    assert.equal(entries.has(dataset), false);
    assert.equal(form().querySelector("textarea").value, "");
  } finally {
    await act(async () => {
      release(Response.json({ code: "staging_unavailable" }, { status: 503 }));
      root.unmount();
      if (root !== firstRoot) firstRoot.unmount();
    });
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.indexedDB;
    delete globalThis.window;
    delete globalThis.document;
  }
});

test("mounted Games opens a confirmed tactic and replays the proved continuation without analysis", async t => {
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  t.after(installBoardGeometry(window));
  window.matchMedia = () => ({ matches: true });
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  globalThis.requestAnimationFrame = callback => setTimeout(callback, 0);
  globalThis.cancelAnimationFrame = clearTimeout;
  const root = createRoot(document.querySelector("main"));
  const game = {
    id: "pin-game", white: "Learner", black: "Opponent", learner_color: "white", dataset: "profile",
    route: { fen: "4k3/8/8/4n3/8/8/8/R6K w - - 0 1", moves: ["a1a2"] },
  };
  const finding = { ...game, ply: 0, played: "a1a2", movement: "a1e1", motif: "Pin",
    continuation: ["a1e1", "e8f7", "e1e5"], exercise: { puzzle: "fixture:tactic", revision: "v2" } };
  const reads = [];
  const launched = [];
  t.mock.method(globalThis, "fetch", async path => {
    const request = new URL(path, "http://tempo.test");
    reads.push(request.pathname);
    switch (request.pathname) {
      case "/api/games":
        return Response.json([], { headers: { "x-tempo-archive-basis": "fixture" } });
      case "/api/games/jobs":
        return Response.json({ code: "view_unavailable" }, { status: 503 });
      case "/api/context":
        return Response.json({ dataset: game.dataset });
      case "/api/games/tactic-scan-status":
        assert.equal(request.searchParams.get("dataset"), game.dataset);
        return Response.json({ dataset: game.dataset, recovery: "running", scan: "previous",
          qualification_pending: true });
      case "/api/games/missed-tactics":
        assert.equal(request.searchParams.get("dataset"), game.dataset);
        return Response.json({ dataset: game.dataset, rows: [finding], more: false });
      case "/api/games/archive/pin-game":
        assert.equal(request.searchParams.get("dataset"), game.dataset);
        return Response.json(game);
      default:
        assert.fail("Unexpected Games read " + path);
    }
  });
  const button = label => Array.from(document.querySelectorAll("button"))
    .find(element => element.textContent.includes(label));
  const click = async label => {
    assert.ok(button(label), "Missing button " + label);
    await act(async () => { button(label).click(); });
  };
  try {
    const Games = await gamesComponent();
    await act(async () => root.render(createElement(Games, { sounds: { cancel() {}, play() {} }, onPracticeTactic: entry => launched.push(entry) })));
    assert.ok(!reads.includes("/api/games/missed-tactics"));
    await click("Missed tactics");
    assert.match(document.body.textContent, /previous archive scan used older tactic detectors/);
    assert.match(document.body.textContent, /awaiting engine qualification/);
    assert.match(document.body.textContent, /Restoring saved missed mates/);
    await click("Pin · Learner vs Opponent");
    const panel = document.querySelector('[aria-label="Review missed tactic"]');
    assert.match(panel.textContent, /Re1 Kf7 Rxe5/);
    await click("Practice tactic");
    assert.ok(!Object.hasOwn(launched[0], "found"));
    assert.deepEqual(launched.map(({ puzzle, revision }) => [puzzle, revision]), [["fixture:tactic", "v2"]]);
    await click("Show tactic · Re1");
    assert.equal(button("Show tactic · Re1").getAttribute("aria-pressed"), "true");
    await click("All games");
    assert.equal(document.querySelector('[aria-label="Review missed tactic"]'), null);
    assert.equal(reads.filter(read => read === "/api/games/missed-tactics").length, 1);
    assert.ok(!reads.some(read => read.startsWith("/api/analysis")));
  } finally {
    await act(async () => root.unmount());
    delete globalThis.document;
    delete globalThis.window;
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
  }
});

test("mounted Games keeps a retained empty missed-tactics page scoped to the list after scan completion", async t => {
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  t.after(installBoardGeometry(window));
  window.matchMedia = () => ({ matches: true });
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  const dataset = "profile";
  const finding = { id: "recovered-game", ply: 0, white: "Learner", black: "Opponent",
    played: "a1a2", movement: "a1e1", motif: "Pin", continuation: ["a1e1"] };
  let scanComplete = false;
  let listUnavailable = false;
  let rows = [];
  let listReads = 0;
  t.mock.method(globalThis, "fetch", async path => {
    const request = new URL(path, "http://tempo.test");
    switch (request.pathname) {
      case "/api/games":
        return Response.json([], { headers: { "x-tempo-archive-basis": "fixture" } });
      case "/api/games/jobs":
        return Response.json([]);
      case "/api/context":
        return Response.json({ dataset });
      case "/api/games/tactic-scan-status":
        assert.equal(request.searchParams.get("dataset"), dataset);
        return Response.json({ dataset, scan: scanComplete ? "scanned" : "scanning",
          recovery: scanComplete ? "done" : "running", qualification_pending: !scanComplete });
      case "/api/games/missed-tactics":
        assert.equal(request.searchParams.get("dataset"), dataset);
        listReads++;
        return listUnavailable
          ? Response.json({ code: "view_unavailable" }, { status: 503 })
          : Response.json({ dataset, rows, more: false });
      default:
        assert.fail("Unexpected Games read " + path);
    }
  });
  try {
    const Games = await gamesComponent();
    t.mock.timers.enable({ apis: ["setTimeout"] });
    const advance = milliseconds => act(async () => { t.mock.timers.tick(milliseconds); });
    await act(async () => root.render(createElement(Games, { sounds: { cancel() {}, play() {} } })));
    const missedTactics = [...document.querySelectorAll("button")]
      .find(button => button.textContent === "Missed tactics");
    await act(async () => missedTactics.click());
    const page = document.querySelector('[aria-label="Missed tactics from your games"]');
    assert.match(page.textContent, /Scanning for tactic candidates/);
    assert.match(page.textContent, /No confirmed misses/);
    assert.equal(listReads, 1);

    scanComplete = true;
    listUnavailable = true;
    await advance(5000);
    await advance(300);
    assert.equal(listReads, 3, "the list refresh and its retry both failed");
    assert.match(page.textContent, /Candidate scan complete/);
    assert.match(page.textContent, /No confirmed misses on this page\./);

    listUnavailable = false;
    rows = [finding];
    await advance(5000);
    assert.equal(listReads, 4);
    assert.match(page.textContent, /Pin · Learner vs Opponent/);
    assert.doesNotMatch(page.textContent, /No confirmed misses/);
  } finally {
    await act(async () => root.unmount());
    delete globalThis.document;
    delete globalThis.window;
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
  }
});

test("mounted Games labels only the immutable played move when analyzing a missed-tactic variation", async t => {
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  t.after(installBoardGeometry(window));
  window.matchMedia = () => ({ matches: true });
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  globalThis.requestAnimationFrame = callback => setTimeout(callback, 0);
  globalThis.cancelAnimationFrame = clearTimeout;
  const root = createRoot(document.querySelector("main"));
  const game = { id: "pin-game", white: "Learner", black: "Opponent", learner_color: "white", dataset: "profile",
    route: { fen: "4k3/8/8/4n3/8/8/8/R6K w - - 0 1", moves: ["a1a2", "e8f7"] } };
  const finding = { ...game, ply: 0, played: "a1a2", movement: "a1e1", motif: "Pin", continuation: ["a1e1", "e8f7", "e1e5"] };
  t.mock.method(globalThis, "fetch", async path => {
    switch (new URL(path, "http://tempo.test").pathname) {
      case "/api/context": return Response.json({ dataset: game.dataset });
      case "/api/games": return Response.json([], { headers: { "x-tempo-archive-basis": "fixture" } });
      case "/api/games/jobs": return Response.json([]);
      case "/api/games/tactic-scan-status": return Response.json({ dataset: game.dataset, recovery: "done", scan: "scanned" });
      case "/api/games/missed-tactics": return Response.json({ dataset: game.dataset, rows: [finding], more: false });
      case "/api/games/archive/pin-game": return Response.json(game);
      default: return Response.json({ status: "unavailable" });
    }
  });
  const button = label => [...document.querySelectorAll("button")].find(element => (element.getAttribute("aria-label") ?? element.textContent).includes(label));
  const click = async label => {
    assert.ok(button(label), "Missing button " + label + ": " + document.body.textContent);
    await act(async () => button(label).click());
  };
  const annotations = () => [...document.querySelectorAll(".analysis-move-row")].filter(row => row.querySelector("small")?.textContent === "Played").map(row => row.dataset.san);
  try {
    const Games = await gamesComponent();
    await act(async () => root.render(createElement(Games, { sounds: { cancel() {}, play() {} } })));
    await click("Missed tactics");
    await click("Pin · Learner vs Opponent");
    await click("Show tactic · Re1");
    await click("Analyze position");
    assert.ok(document.querySelector('[aria-label="Move analysis"]'));
    assert.deepEqual(annotations(), [], "The hypothetical reply Kf7 was never played after Re1");
    await click("First position");
    assert.deepEqual(annotations(), ["Ra2"], "The original game move remains annotated at the shared prefix");
    await click("Next move");
    assert.deepEqual(annotations(), [], "Stepping back into the detector branch must not annotate its continuation");
    await act(async () => document.querySelector(".analysis-pgn a").click());
    await act(async () => {
      const textarea = document.querySelector(".analysis-pgn textarea");
      textarea.value = "1... Kf7 2. Rxe5";
      textarea.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    await click("Import PGN branches");
    assert.match(document.body.textContent, /Rxe5/, "the report branch remains available for analysis");
    assert.ok(!button("Add analysis line to repertoire"), "a report variation cannot become a raw game draft");
    await click("Back to game");
    await click("Played continuation · Ra2");
    await click("Analyze position");
    assert.deepEqual(annotations(), ["Kf7"], "The same reply is annotated on the original game history");
  } finally {
    await act(async () => root.unmount());
    delete globalThis.document;
    delete globalThis.window;
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
  }
});

test("mounted Games preserves the addressed comparison repertoire when authoring imported branches", async t => {
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  t.after(installBoardGeometry(window));
  window.matchMedia = () => ({ matches: true });
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  globalThis.requestAnimationFrame = callback => setTimeout(callback, 0);
  globalThis.cancelAnimationFrame = clearTimeout;
  const storage = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
  Object.defineProperty(globalThis, "localStorage", { configurable: true, value: { getItem: () => null, setItem() {}, removeItem() {} } });
  const root = createRoot(document.querySelector("main"));
  const game = { id: "reviewed-game", white: "Learner", black: "Opponent", learner_color: "white", dataset: "profile",
    route: { fen: "", moves: ["e2e4", "e7e5", "g1f3"] } };
  const first = { id: "original-book", color: "white", example_line: "Open Game" };
  const second = { id: "comparison-book", color: "white", example_line: "Sicilian" };
  const current = { card: "a".repeat(64), version: "opening:1:origin" };
  const similar = { card: "b".repeat(64), version: "opening:1:similar" };
  const other = new Chess(); other.move("e4"); other.move("c5");
  const otherFen = other.fen();
  const line = { kind: "editable", dataset: game.dataset, id: "comparison-line", name: "Sicilian line", ply: 2, start_at: 0,
    repertoire_id: second.id, color: "white", revision: 3, route: { fen: new Chess().fen(), moves: ["e2e4", "c7c5", "g1f3", "d7d6"] } };
  const handoffs = [];
  t.mock.method(globalThis, "fetch", async (path, request) => {
    const address = new URL(path, "http://tempo.test");
    const body = request?.body && JSON.parse(request.body);
    switch (address.pathname) {
      case "/api/context": return Response.json({ dataset: game.dataset });
      case "/api/games": return Response.json([game], { headers: { "x-tempo-archive-basis": "fixture" } });
      case "/api/games/jobs": return Response.json([]);
      case "/api/games/archive/reviewed-game": return Response.json(game);
      case "/api/games/archive/reviewed-game/repertoires": return Response.json({ game: game.id, learner_color: "white", choices: [first], more: false });
      case "/api/games/archive/reviewed-game/opening-review/original-book": return Response.json({ game: game.id, repertoire: first.id,
        basis: "a".repeat(64), outcome: "departure", color: "white", ply: 2, move_number: 2, played: "Nf3", prepared: ["Bc4"] });
      case "/api/openings/repertoires": return Response.json([first, second]);
      case "/api/openings/similar-moves": return Response.json({ status: "ranked", moves: [], nearby: body?.nearby && body.repertoire_id === second.id ? [{
        target: similar, first_move: "g1f3", san: "Nf3", distance: 3, example: { fen: otherFen, position_id: "similar-position" },
      }] : [] });
      case "/api/openings/consistency/reply":
        assert.equal(body.repertoire, first.id);
        return Response.json({ kind: "saved", first_move: "f1c4", target: current });
      case "/api/openings/pgn": return Response.json({ main: { fen: otherFen, moves: ["g1f3", "b8c6"] }, variations: [{ fen: otherFen, moves: ["g1f3", "e7e6"] }] });
      case "/api/openings/edit":
        assert.equal(address.searchParams.get("dataset"), game.dataset);
        assert.equal(address.searchParams.get("card"), similar.card);
        return Response.json(line);
      default: return Response.json({ status: "unavailable" });
    }
  });
  const until = async (check, label) => {
    for (let tries = 0; tries < 150; tries++) {
      const result = check();
      if (result) return result;
      await act(async () => new Promise(resolve => setTimeout(resolve, 20)));
    }
    assert.fail(`Missing ${label}: ${document.body.textContent}`);
  };
  const button = (label, parent = document) => [...parent.querySelectorAll("button")].find(element => element.textContent.trim() === label);
  const click = async (label, parent = document) => {
    const target = await until(() => button(label, parent), label);
    await act(async () => target.click());
  };
  try {
    const Games = await gamesComponent();
    await act(async () => root.render(createElement(Games, { sounds: { cancel() {}, play() {} }, addOpening: route => handoffs.push(route) })));
    await click("Learner vs Opponent");
    await click("Analyze your move with Stockfish");
    await click("Similar positions");
    const option = await until(() => document.querySelector('option[value="comparison-book/white"]'), "comparison repertoire choice");
    await act(async () => { option.selected = true; option.closest("select").dispatchEvent(new window.Event("change", { bubbles: true })); });
    await click("Nf3 · Distance 3");
    const article = await until(() => document.querySelectorAll('section[aria-label="Compare positions"] article')[1], "similar saved position");
    await click("Analyze position", article);
    await click("Paste PGN", article);
    await act(async () => { const field = article.querySelector("textarea"); field.value = "2. Nf3 Nc6 (2... e6)";
      field.dispatchEvent(new window.Event("input", { bubbles: true })); });
    await click("Import PGN branches", article);
    await click("Edit reply with draft branches", article);
    await click("Add imported branches to repertoire");
    assert.deepEqual(handoffs, [{ fen: line.route.fen, moves: ["e2e4", "c7c5", "g1f3", "b8c6"],
      variations: [["e2e4", "c7c5", "g1f3", "e7e6"]], start_at: 2, dataset: game.dataset, color: "white",
      savedRef: { kind: "edit", dataset: game.dataset, ...similar, id: line.id, revision: line.revision },
      destination: { id: second.id, color: "white", example_line: line.name }, source: "game" }]);
  } finally {
    await act(async () => root.unmount());
    if (storage) Object.defineProperty(globalThis, "localStorage", storage); else delete globalThis.localStorage;
    delete globalThis.document;
    delete globalThis.window;
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
  }
});

test("mounted Games bounds tactical trend reads, filters locally and replays a verified success", async t => {
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  t.after(installBoardGeometry(window));
  window.matchMedia = () => ({ matches: true });
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  globalThis.requestAnimationFrame = callback => setTimeout(callback, 0);
  globalThis.cancelAnimationFrame = clearTimeout;
  const root = createRoot(document.querySelector("main"));
  const game = { dataset: "profile", white: "Learner", black: "Opponent", id: "g", learner_color: "white",
    route: { fen: "", moves: ["e2e4"] } };
  const date = "2026-12-27";
  const requests = [], unexpected = [];
  let revision = 1, stop, hold = false, active = 0, peak = 0, denied = false;
  t.mock.timers.enable({ apis: ["setTimeout"] });
  t.mock.method(globalThis, "fetch", async (path, { signal }) => {
    const { pathname, searchParams } = new URL(path, "http://tempo.test");
    const query = Object.fromEntries(searchParams);
    switch (pathname) {
      case "/api/games": return Response.json([], { headers: { "x-tempo-archive-basis": "v1" } });
      case "/api/context": return Response.json({ dataset: game.dataset });
      case "/api/games/jobs": return Response.json([]);
      case "/api/games/tactical-trends":
        requests.push(query);
        if (hold) {
          peak = Math.max(peak, ++active);
          stop = signal;
          await new Promise(resolve => signal.addEventListener("abort", resolve));
          active--;
        }
        if (query.range === "all") {
          return Response.json({ dataset: game.dataset, revision, today: date, earliest: "1980-01-01",
            start: query.end ? "2020-12-29" : "2023-12-29", end: query.end || date, pending: 0,
            undated: 0, coverage: [], days: [] });
        }
        return Response.json({ dataset: game.dataset, revision, today: date, earliest: date,
          start: "2026-09-29", end: date, pending: 1, undated: 0,
          coverage: [{ day: date, games: 2, complete: 1 }],
          days: [{ day: date, motif: "Fork", found: revision, missed: 0, equivalent: 1 },
            { day: date, motif: "Pin", found: 0, missed: 3, equivalent: 0 }] });
      case "/api/games/tactical-opportunities":
        requests.push(query);
        if (denied) return Response.json({ code: "opening_answer_withheld", error: "Hidden during Study" }, { status: 409 });
        if (query.cursor) return Response.json({ error: "Stale results" }, { status: 409 });
        return Response.json({ dataset: game.dataset, revision, next: "opaque", items: [
          { game: game.id, white: game.white, black: game.black, day: date, ply: 0,
            motif: "Fork", outcome: "found", played: "e2e4", solution: "e2e4" }] });
      case "/api/games/archive/g":
        requests.push(query);
        return Response.json(game);
      default:
        unexpected.push(path);
        return Response.json({}, { status: 403 });
    }
  });
  const click = async label => {
    const button = [...document.querySelectorAll("button")].find(item => item.textContent === label);
    assert.ok(button, label);
    await act(async () => button.click());
  };
  const accuracy = () => document.querySelector(".trend-summary dd")?.textContent;
  const advance = ms => act(async () => t.mock.timers.tick(ms));
  try {
    const Games = await gamesComponent();
    await act(async () => root.render(createElement(Games, { sounds: { cancel() {}, play() {} } })));
    assert.deepEqual(requests, []);
    await click("Tactical trends");
    assert.deepEqual(requests, [{ dataset: "profile", range: "90" }]);
    assert.equal(accuracy(), "25.0%");
    assert.match(document.body.textContent, /Partial coverage/);
    await click("Fork");
    await click("7d");
    assert.equal(accuracy(), "100.0%");
    assert.equal(requests.length, 1);
    await click("View this 7-day window");
    assert.deepEqual(requests.at(-1), { dataset: "profile", revision: "1", start: "2026-12-21", end: date, motif: "Fork" });
    await click("Found");
    assert.equal(requests.at(-1).outcome, "found");
    await act(async () => document.querySelector(".trend-game").click());
    assert.match(document.querySelector('[aria-label="Tactical opportunity"]').textContent, /Fork · Found.*Verified move · e4/);
    assert.deepEqual(requests.at(-1), { dataset: "profile" });
    denied = true;
    await advance(5000);
    assert.ok(!document.querySelector('[aria-label="Tactical opportunity"]'));
    assert.match(document.body.textContent, /Hidden during Study/);
    assert.equal(accuracy(), "100.0%");
    denied = false;
    await advance(5000);
    assert.match(document.querySelector('[aria-label="Tactical opportunity"]').textContent, /Verified move · e4/);
    await click("Next page");
    assert.equal(requests.at(-1).cursor, "opaque");
    assert.match(document.body.textContent, /Analysis has changed/);
    revision++;
    await click("Reload trends");
    assert.equal(accuracy(), "100.0%");
    await click("Clear motif");
    assert.equal(accuracy(), "40.0%");
    assert.equal(document.querySelector(".trend-game"), null);
    await click("All history");
    assert.match(document.body.textContent, /Showing up to 1,095 days/);
    await click("Earlier history");
    assert.deepEqual(requests.at(-1), { dataset: "profile", range: "all", end: "2023-12-28" });
    assert.match(document.body.textContent, /No dated games in this period/);
    assert.equal(accuracy(), "—");
    await click("Later history");
    assert.deepEqual(requests.at(-1), { dataset: "profile", range: "all" });
    await click("90 days");
    hold = true;
    await advance(15000);
    assert.ok(stop && !stop.aborted);
    await advance(30000);
    assert.equal(peak, 1);
    await act(async () => {
      document.hidden = true;
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
    assert.equal(stop.aborted, true);
    const before = requests.length;
    await advance(30000);
    assert.equal(requests.length, before);
    await act(async () => {
      document.hidden = false;
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
    assert.deepEqual(requests.slice(before).map(request => request.range ?? request.outcome).sort(), ["90", "found"]);
    await click("All games");
    assert.equal(stop.aborted, true);
    await advance(30000);
    assert.equal(requests.length, before + 2);

    hold = false;
    const Dashboard = await gamesComponent("TacticalTrends");
    let jump;
    await act(async () => root.render(createElement(Dashboard, { dataset: game.dataset,
      open: address => { jump = { ...address, source: "tactical-trends" }; } })));
    await click("View period opportunities");
    await act(async () => document.querySelector(".trend-game").click());
    assert.deepEqual(Object.keys(jump).sort(), ["dataset", "id", "ply", "report", "source"]);
    denied = true;
    await act(async () => root.render(createElement(Games, { jump, sounds: { cancel() {}, play() {} } })));
    assert.ok(!document.querySelector('[aria-label="Tactical opportunity"]'));
    assert.match(document.body.textContent, /Hidden during Study/);
    denied = false;
    await advance(5000);
    assert.match(document.querySelector('[aria-label="Tactical opportunity"]').textContent, /Fork · Found.*Verified move · e4/);
    await click("Show tactic · e4");
    assert.equal(document.querySelector('[aria-label="Tactical opportunity"] button[aria-pressed=true]').textContent,
      "Show tactic · e4");
    assert.deepEqual(unexpected, []);
  } finally {
    await act(async () => root.unmount());
    delete globalThis.requestAnimationFrame;
    delete globalThis.cancelAnimationFrame;
    delete globalThis.document;
    delete globalThis.window;
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
  }
});

for (const tab of ["Missed tactics", "Forks", "Better captures"]) {
  test("mounted Games revalidates the retained solution and preserves played replay · " + tab, async t => {
    const { document, window } = parseHTML("<html><body><main></main></body></html>");
    t.after(installBoardGeometry(window));
    window.matchMedia = () => ({ matches: true });
    Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
    const root = createRoot(document.querySelector("main"));
    const Games = await gamesComponent();
    t.mock.timers.enable({ apis: ["setTimeout"] });
    globalThis.requestAnimationFrame = callback => setTimeout(callback, 0);
    globalThis.cancelAnimationFrame = clearTimeout;
    const channels = new Set();
    const original = globalThis.BroadcastChannel;
    globalThis.BroadcastChannel = class {
      constructor(name) { if (name === "tempo-opening-disclosure") channels.add(this); }
      close() { channels.delete(this); }
    };
    t.after(async () => {
      await act(async () => root.unmount());
      globalThis.BroadcastChannel = original;
      for (const key of ["window", "document", "IS_REACT_ACT_ENVIRONMENT", "requestAnimationFrame", "cancelAnimationFrame"]) delete globalThis[key];
      assert.equal(channels.size, 0);
    });
    const game = { id: "g", white: "A", black: "B", dataset: "d", learner_color: "white",
      route: { fen: "4k3/8/8/8/8/n7/8/R6K w - - 0 1", moves: ["a1a2"] } };
    const row = { ...game, ply: 0, piece: "rook", played: "a1a2", movement: "a1a3" };
    const capture = tab === "Better captures";
    const fork = tab === "Forks";
    const solution = capture ? "Better capture · Rxa3" : fork ? "Correct fork · Rxa3" : "Show tactic · Rxa3";
    const report = capture ? "archive/g/better-captures" : fork ? "forks" : "missed-tactics";
    let denied = false, reads = 0, pending, finish, hold = false;
    t.mock.method(globalThis, "fetch", async (path, { signal }) => {
      switch (new URL(path, "http://tempo.test").pathname) {
        case "/api/context": return Response.json({ dataset: "d" });
        case "/api/games": return Response.json([game], { headers: { "x-tempo-archive-basis": "v1" } });
        case "/api/games/jobs": return Response.json([]);
        case "/api/games/archive/g": return Response.json(game);
        case "/api/games/tactic-scan-status": return Response.json({ dataset: "d", recovery: "done", scan: "scanned", qualification_pending: false });
        case "/api/games/" + report:
          reads++;
          if (denied) return Response.json({ code: "opening_answer_withheld", error: "Hidden during Study" }, { status: 409 });
          if (hold) {
            pending = signal;
            await new Promise(resolve => { finish = resolve; });
          }
          return Response.json(capture ? { dataset: "d", game: "g", moves: [row] } : fork ?
            { moves: 2, games: 1, next: null, rows: [{ ...row, movement: "a1b1" }, row] } :
            { dataset: "d", more: false, rows: [{ ...row, motif: "Pin", continuation: [row.movement] }] });
        default: return Response.json({ status: "unavailable" });
      }
    });
    const click = async label => {
      const button = [...document.querySelectorAll("button")].find(b => b.textContent.includes(label) || b.getAttribute("aria-label")?.includes(label));
      assert.ok(button, label + " in " + document.body.textContent);
      await act(async () => button.click());
    };
    const advance = ms => act(async () => t.mock.timers.tick(ms));
    const signal = () => act(async () => { for (const channel of [...channels]) channel.onmessage?.({}); });
    await act(async () => root.render(createElement(Games, { sounds: { play() {}, cancel() {} } })));
    if (capture) {
      await click("A vs B");
      const details = [...document.querySelectorAll("summary")].find(node => node.textContent === tab).parentElement;
      await act(async () => {
        details.open = true;
        details.dispatchEvent(new window.Event("toggle"));
      });
    } else {
      await click(tab);
      if (fork) await advance(100);
    }
    const select = capture ? "Review 1." : fork ? "a1a3" : "Pin · A vs B";
    await click(select);
    await click(solution);
    assert.equal(reads, 1);
    denied = true;
    await advance(5000);
    assert.doesNotMatch(document.body.textContent, /Rxa3|a1a3|Pin · A|Rook fork/);
    assert.match(document.body.textContent, /Hidden during Study/);
    assert.ok(document.querySelector('[aria-label="Game details"]'));
    await click("Next move");
    assert.match(document.body.textContent, /Ra2/);
    if (!fork && !capture) assert.match(document.body.textContent, /Candidate scan complete/);
    denied = false;
    await signal();
    await click(select);
    await click(solution);
    hold = true;
    await advance(5000);
    assert.ok(pending && !pending.aborted);
    await act(async () => {
      document.hidden = true;
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
    assert.equal(pending.aborted, true);
    assert.doesNotMatch(document.body.textContent, /Rxa3|a1a3|Pin · A|Rook fork/);
    hold = false;
    denied = true;
    await act(async () => {
      finish();
      document.hidden = false;
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
    assert.match(document.body.textContent, /Hidden during Study/);
    assert.doesNotMatch(document.body.textContent, /Rxa3|a1a3/);
    denied = false;
    await advance(5000);
    await click(select);
    await click(solution);
    await click("Analyze position");
    assert.ok(document.querySelector('[aria-label="Move analysis"]'));
    denied = true;
    await signal();
    assert.ok(!document.querySelector('[aria-label="Move analysis"]'), document.body.textContent);
    assert.doesNotMatch(document.body.textContent, /Rxa3/);
    denied = false;
    await advance(5000);
    assert.ok(document.querySelector('[aria-label="Move analysis"]'));
    await click("Back to game");
    const before = reads;
    await advance(5000);
    if (!capture) {
      assert.equal(reads, before + 1, "replay and remounted list share one revalidation");
      hold = true;
      await advance(5000);
      const held = reads;
      assert.ok(!pending.aborted);
      await advance(1000);
      assert.equal(pending.aborted, true);
      await advance(300);
      assert.equal(reads, held, "a retry cannot overlap a timed-out report");
      hold = false;
      await signal();
      assert.equal(reads, held);
      await act(async () => finish());
      assert.equal(reads, held + 1);
    }
  });
}
