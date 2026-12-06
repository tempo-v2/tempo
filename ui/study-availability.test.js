import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { Chess } from "chess.js";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";

test("mounted Study resumes its retained prompt through typed read failures and a visibility change", async t => {
  const { outputFiles: [bundle] } = await build({
    stdin: {
      contents: 'export { Study } from "./src/study.jsx"; export { Notifications } from "./src/notifications.jsx";',
      resolveDir: fileURLToPath(new URL(".", import.meta.url)),
    },
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"],
    loader: { ".svg": "dataurl" }, write: false,
  });
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  window.matchMedia = () => ({ matches: true });
  const globals = {
    window, document, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ getPropertyValue: () => "" }),
    ResizeObserver: class { observe() {} disconnect() {} }, sessionStorage: { getItem: () => null },
  };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, globalThis[key]]));
  Object.assign(globalThis, globals);
  const main = document.querySelector("main");
  const root = createRoot(main);
  try {
    const module = { exports: {} };
    new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
    const { Study, Notifications } = module.exports;
    const chess = new Chess();
    const prompt = {
      dataset: "retained", attempt: 19, kind: "tactic", activity_mode: "single_answer", color: "white",
      fen: chess.fen(), legal: chess.moves({ verbose: true }).map(move => move.lan), result: null,
    };
    let currentReads = 0;
    let concurrent = 0;
    let peak = 0;
    const firstRequest = Promise.withResolvers();
    const recovered = Promise.withResolvers();
    const unavailable = () => Response.json(
      { code: "view_unavailable", error: "This view is temporarily unavailable." }, { status: 503 });
    t.mock.method(globalThis, "fetch", async (path, options) => {
      switch (new URL(path, "http://tempo.test").pathname) {
        case "/api/study":
          currentReads += 1;
          concurrent += 1;
          peak = Math.max(peak, concurrent);
          try {
            if (currentReads === 1) {
              firstRequest.resolve(options.signal);
              await new Promise((_, reject) => {
                options.signal.addEventListener("abort", () => reject(options.signal.reason), { once: true });
              });
            }
            if (currentReads < 4) return unavailable();
            recovered.resolve(true);
            return Response.json(prompt);
          } finally {
            concurrent -= 1;
          }
        case "/api/study/counts": return unavailable();
        case "/api/study/card-notes": return Response.json(null);
        default: assert.fail("Unexpected request during retained Study resume " + path);
      }
    });
    await act(async () => root.render(createElement(Notifications, null,
      createElement(Study, { sounds: { play() {}, cancel() {} } }))));
    const signal = await firstRequest.promise;
    await act(async () => {
      document.hidden = true;
      document.dispatchEvent(new window.Event("visibilitychange"));
    });
    assert.equal(signal.aborted, true);
    assert.equal(currentReads, 1);
    await act(async () => {
      document.hidden = false;
      document.dispatchEvent(new window.Event("visibilitychange"));
      const withinWindow = AbortSignal.timeout(6000);
      assert.equal(await Promise.race([recovered.promise, new Promise(resolve => {
        withinWindow.addEventListener("abort", () => resolve(false), { once: true });
      })]), true, "the retained prompt should recover after two consecutive 503s");
    });
    assert.match(main.textContent, /Reveal answer/);
    assert.equal(currentReads, 4);
    assert.equal(peak, 1);
  } finally {
    await act(async () => root.unmount());
    for (const [key, value] of Object.entries(previous)) {
      if (value === undefined) delete globalThis[key];
      else globalThis[key] = value;
    }
  }
});
