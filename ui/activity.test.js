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
      services: [], producers: [], second: 60,
      history: [{ minute: 1, operations: {}, child_cpu_peak_percent: { stockfish: 175 } }],
    })));
    const bar = document.querySelector("progress");
    assert.equal(bar.getAttribute("value"), "420");
    assert.equal(bar.getAttribute("max"), "1000");
    assert.match(document.querySelector("main").textContent, /420 of 1,000 games · about 6m 0s left/);
    assert.match(document.querySelector("table").textContent, /stockfish0——175%/);
    assert.ok(requests.every(request => request.method === undefined));
  } finally {
    await act(async () => root.unmount());
  }
});
