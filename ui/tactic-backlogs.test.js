import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";

test("mounted Tactics issues only the selected backlog and resumes an active card", async t => {
  const { outputFiles: [bundle] } = await build({
    stdin: {
      contents: `export { Tactics } from "./src/library.jsx";
                 export { Notifications } from "./src/notifications.jsx";`,
      resolveDir: fileURLToPath(new URL(".", import.meta.url)),
    },
    bundle: true,
    platform: "node",
    format: "cjs",
    external: ["react", "react-dom"],
    loader: { ".svg": "dataurl" },
    write: false,
  });
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => Object.assign(new EventTarget(), { matches: true });
  const storage = { getItem: () => null, setItem() {}, removeItem() {} };
  const globals = {
    window, document, sessionStorage: storage, localStorage: storage,
    IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: callback => setTimeout(() => callback(performance.now()), 0),
    cancelAnimationFrame: clearTimeout,
  };
  const previous = Object.getOwnPropertyDescriptors(globalThis);
  for (const [name, value] of Object.entries(globals)) {
    Object.defineProperty(globalThis, name, { value, configurable: true });
  }
  const root = createRoot(document.querySelector("main"));
  try {
    const module = { exports: {} };
    new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
    const { Tactics, Notifications } = module.exports;
    const dataset = "tactic-backlog-fixture";
    const card = {
      dataset, attempt: 12, activity_mode: "single_answer", kind: "tactic", result: null,
      fen: "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1",
      color: "white", legal: ["e2e4"],
    };
    let active = null;
    const requests = [];
    t.mock.method(globalThis, "fetch", async (path, options) => {
      const method = options?.method ?? "GET";
      const body = options?.body ? JSON.parse(options.body) : undefined;
      requests.push(body ? { method, path, body } : { method, path });
      switch (path) {
        case "/api/context":
          return Response.json({ dataset });
        case "/api/tactics/packs":
          return Response.json({ dataset, revision: null, themes: [] });
        case "/api/tactics/game-puzzles?dataset=" + dataset:
          return Response.json({ dataset, rows: [], next: null });
        case "/api/tactics/game-puzzles/archive?dataset=" + dataset:
          return Response.json({ phase: "complete", revision: 0 });
        case "/api/study":
          return Response.json(active);
        case "/api/study/next?source=captured":
          return Response.json(null);
        case "/api/study/next?source=games":
          active = card;
          return Response.json(active);
        default:
          assert.fail("Unexpected request " + path);
      }
    });
    const button = label => [...document.querySelectorAll("button")].find(el => el.textContent === label);
    const flush = () => act(() => new Promise(resolve => setImmediate(resolve)));
    const click = async label => {
      assert.ok(button(label), label);
      await act(async () => { button(label).click(); });
      await flush();
    };
    const reads = (...paths) => paths.map(path => ({ method: "GET", path }));
    const next = source => ({
      method: "POST", path: "/api/study/next?source=" + source, body: { after: null, dataset },
    });
    const sounds = { play() {}, cancel() {} };
    await act(async () => {
      root.render(createElement(Notifications, null, createElement(Tactics, { sounds })));
    });
    await flush();
    assert.deepEqual(requests.splice(0), reads("/api/tactics/packs", "/api/context"));

    await click("Captured");
    assert.deepEqual(requests.splice(0), [...reads("/api/study", "/api/context"), next("captured")]);
    assert.match(document.body.textContent, /No due or new puzzles are ready in this backlog/);

    await click("From your games");
    assert.deepEqual(requests.splice(0).map(request => request.path).sort(), [
      "/api/context", "/api/tactics/game-puzzles?dataset=" + dataset,
      "/api/tactics/game-puzzles/archive?dataset=" + dataset,
    ].sort());
    await click("Scheduled Study");
    assert.deepEqual(requests.splice(0), [...reads("/api/study", "/api/context"), next("games")]);
    assert.match(document.body.textContent, /White to move/);
    assert.ok(button("Reveal answer"));

    await click("Captured");
    assert.deepEqual(requests, reads("/api/study"));
    assert.match(document.body.textContent, /Continuing your active Study card before the backlog/);
    assert.ok(button("Reveal answer"));
  } finally {
    await act(async () => { root.unmount(); });
    for (const name of Object.keys(globals)) {
      if (previous[name]) Object.defineProperty(globalThis, name, previous[name]);
      else delete globalThis[name];
    }
  }
});
