import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";

test("Activity mounts one visible dataset-scoped read and displays grouped progress", async t => {
  const dir = fileURLToPath(new URL(".", import.meta.url));
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: dir, bundle: true, entryPoints: ["src/activity.jsx"],
    platform: "node", format: "cjs", external: ["react", "react-dom"], write: false,
  });
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const { Activity } = module.exports;
  const { window, document } = parseHTML("<html><body><main></main></body></html>");
  Object.assign(globalThis, { window, document, IS_REACT_ACT_ENVIRONMENT: true });
  const root = createRoot(document.querySelector("main"));
  const requests = [];
  let reply;
  t.mock.method(globalThis, "fetch", (url, request) => {
    requests.push({ url, ...request });
    if (url === "/api/context") return Promise.resolve(Response.json({ dataset: "test" }));
    return new Promise(resolve => { reply = resolve; });
  });
  try {
    await act(async () => root.render(createElement(Activity)));
    assert.deepEqual(requests.map(request => request.url), ["/api/context", "/api/activity?dataset=test"]);
    await act(async () => reply(Response.json({
      progress: [{ name: "Knight-fork detection", completed: 420, total: 1000, state: "running", eta_seconds: 360, version: 1, cohorts: 6 }],
      stockfish_backlog: { searches: 36, unknown_findings: 2 },
      services: [
        { name: "Engine search", category: "Stockfish", calls: 3, run_ms: 78, active: 1, busy: 0,
          max_wait_ms: 4, max_run_ms: 40, child_cpu_percent: 91 },
        { name: "Confirmation", category: "Stockfish", calls: 1, run_ms: 40, busy: 0,
          max_wait_ms: 2, max_run_ms: 40 },
        { name: "Database read", category: "Database", calls: 1000, run_ms: 40000, busy: 0,
          max_wait_ms: 2, max_run_ms: 40 },
      ],
      producers: [{ source: "tactic_worker", stale: false, dropped: 0, recent_child_cpu_percent: 84,
        engine_queue: { waiting: 2, running: 1, completed: 3, reused: 7, unsuccessful: 0,
          memory_hits: 2, disk_hits_by_age: [1, 0, 0, 4, 0] } },
        { source: "stockfish_cache", stale: false, dropped: 0,
          stockfish_cache: { bytes: 52428800, evictions: 16, writes_paused: true } },
      ],
      second: 60,
      history: [{ minute: 1, operations: {}, child_cpu_peak_percent: { stockfish: 175 },
        enqueued: { scan_job_admission: 2, scan_game_admission: 3, qualification_search_admission: 29 },
      }],
    })));
    const bar = document.querySelector("progress");
    assert.equal(bar.getAttribute("value"), "420");
    assert.equal(bar.getAttribute("max"), "1000");
    assert.match(document.querySelector("main").textContent, /420 of 1,000 games · about 6m 0s left/);
    assert.match(document.querySelector("table").textContent, /stockfish0———175%/);
    assert.match(document.querySelector("main").textContent, /36 identified game-tactic searches remaining/);
    assert.match(document.querySelector("main").textContent, /2 game-tactic findings have an unknown search count/);
    assert.match(document.querySelector("main").textContent, /2 at the engine awaiting a slot · 1 in flight · 3 completed · 7 reused/);
    assert.match(document.querySelector("main").textContent, /50 MiB on disk · 16 evicted since cache startup · Cache writes paused/);
    assert.match(document.querySelector("main").textContent, /2 memory hits · 5 disk hits · 1 under 1 hour · 4 7 days or older/);
    assert.match(document.querySelector("[aria-labelledby=activity-resources]").textContent, /91% CPU sampled.*84% CPU from recently finished searches/);
    assert.match(document.querySelector("main").textContent, /2 scan jobs · 3 game scan assignments · 29 searches queued for qualification/);
    const resources = document.querySelector("[aria-labelledby=activity-resources]").textContent;
    assert.match(resources, /4 measured calls · 118 ms summed elapsed run · Longest queue wait 4 ms · Longest run 40 ms/);
    assert.match(resources, /1,000 measured calls · 40,000 ms summed elapsed run · Longest queue wait 2 ms · Longest run 40 ms/);
    assert.ok(requests.every(request => request.method === undefined));
  } finally {
    await act(async () => root.unmount());
  }
});
