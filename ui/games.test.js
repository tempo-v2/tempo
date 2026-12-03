import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";

async function gamesComponent() {
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: fileURLToPath(new URL(".", import.meta.url)),
    entryPoints: ["src/games.jsx"],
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
  return module.exports.Games;
}

test("mounted Games keeps archive browsing independent of Runner job status", async t => {
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  Object.assign(globalThis, { document, window, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  try {
    const Games = await gamesComponent();
    t.mock.timers.enable({ apis: ["setTimeout"] });
    const archiveRequests = [];
    let game = { id: "first-game", white: "Learner", black: "Opponent", played_on: "2026.11.01" };
    let basis = "archive-version";
    const job = {
      id: 1, provider: "archive", operation: "scan", status: "running",
      added: 0, existing: 0, rejected: 0, found: 0, error: null,
    };
    const jobReplies = [[job], [{ ...job, status: "done", added: 3 }], { invalid: true }, [null]];
    let jobsReads = 0;
    t.mock.method(globalThis, "fetch", async path => {
      const request = new URL(path, "http://tempo.test");
      switch (request.pathname) {
        case "/api/games/jobs":
          return jobsReads < jobReplies.length
            ? Response.json(jobReplies[jobsReads++])
            : Response.json({ code: "view_unavailable" }, { status: 503 });
        case "/api/games": {
          archiveRequests.push(request.search);
          const headers = { "x-tempo-archive-basis": basis };
          return request.searchParams.get("known_basis") === basis
            ? new Response(null, { status: 204, headers })
            : Response.json([game], { headers });
        }
        default: assert.fail("Unexpected Games read " + path);
      }
    });
    const archivedGame = () => document.querySelector('table[aria-label="Game archive"] button[aria-pressed]')?.textContent;
    const scanStatus = () => document.querySelector('[role="status"]')?.textContent;
    const advance = milliseconds => act(async () => { t.mock.timers.tick(milliseconds); });

    await act(async () => { root.render(createElement(Games)); });
    assert.equal(archivedGame(), "Learner vs Opponent");
    assert.match(scanStatus(), /Scanning archive/);
    assert.deepEqual(archiveRequests, [""]);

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
  } finally {
    await act(async () => { root.unmount(); });
    delete globalThis.IS_REACT_ACT_ENVIRONMENT;
    delete globalThis.window;
    delete globalThis.document;
  }
});
