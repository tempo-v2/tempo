import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { Chess } from "chess.js";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";

const wait = ms => new Promise(resolve => setTimeout(resolve, ms));

test("mounted Study pauses required reads and bounds retries for Current and Context", { timeout: 20_000 }, async t => {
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
    let contextMode = false;
    let contextReads = 0;
    let nextCommands = 0;
    let waitForUnmount = false;
    const firstRequest = Promise.withResolvers();
    const firstFailure = Promise.withResolvers();
    const timedOut = Promise.withResolvers();
    const recovered = Promise.withResolvers();
    const contextRetry = Promise.withResolvers();
    const contextExhausted = Promise.withResolvers();
    const contextRecovered = Promise.withResolvers();
    const nextReply = Promise.withResolvers();
    const unmountRequest = Promise.withResolvers();
    const untilAbort = signal => new Promise((_, reject) => {
      signal.addEventListener("abort", () => reject(signal.reason), { once: true });
    });
    const unavailable = () => Response.json(
      { code: "view_unavailable", error: "This view is temporarily unavailable." }, { status: 503 });
    t.mock.method(globalThis, "fetch", async (path, options) => {
      switch (new URL(path, "http://tempo.test").pathname) {
        case "/api/study":
          if (waitForUnmount) {
            unmountRequest.resolve(options.signal);
            await untilAbort(options.signal);
          }
          if (contextMode) return Response.json(null);
          currentReads += 1;
          concurrent += 1;
          peak = Math.max(peak, concurrent);
          try {
            if (currentReads === 1) {
              firstRequest.resolve(options.signal);
              await untilAbort(options.signal);
            }
            if (currentReads === 2) firstFailure.resolve();
            if (currentReads === 2) return unavailable();
            if (currentReads === 3) {
              try {
                await untilAbort(options.signal);
              } finally {
                timedOut.resolve(options.signal.reason);
              }
            }
            recovered.resolve(true);
            return Response.json(prompt);
          } finally {
            concurrent -= 1;
          }
        case "/api/context":
          assert.equal(contextMode, true);
          contextReads += 1;
          if (contextReads === 2) contextRetry.resolve();
          if (contextReads === 4) contextExhausted.resolve();
          if (contextReads < 5) return unavailable();
          if (contextReads === 5) return Response.json({ code: "context_error", error: "Context failed." }, { status: 503 });
          if (contextReads === 6) throw new TypeError("Load failed");
          contextRecovered.resolve();
          return Response.json({ dataset: prompt.dataset });
        case "/api/study/next":
          assert.equal(options.method, "POST");
          assert.deepEqual(JSON.parse(options.body), { after: null, dataset: prompt.dataset });
          nextCommands += 1;
          return nextReply.promise;
        case "/api/study/opening-corrections": return Response.json({ state: "unavailable" });
        case "/api/study/counts": return unavailable();
        case "/api/study/card-notes": return Response.json(null);
        default: assert.fail("Unexpected request during retained Study resume " + path);
      }
    });
    const sounds = { play() {}, cancel() {} };
    const renderStudy = (overlayOpen = false) => root.render(createElement(Notifications, null,
      createElement(Study, { sounds, overlayOpen })));
    await act(async () => renderStudy(true));
    assert.equal(currentReads, 0, "a Study mounted under an overlay must wait");
    await act(async () => renderStudy());
    const signal = await firstRequest.promise;
    await act(async () => renderStudy(true));
    assert.equal(signal.aborted, true, "covering Study must cancel the in-flight delivery");
    await act(async () => {
      document.hidden = true;
      document.dispatchEvent(new window.Event("visibilitychange"));
      renderStudy();
    });
    assert.equal(currentReads, 1);
    await act(async () => {
      document.hidden = false;
      document.dispatchEvent(new window.Event("visibilitychange"));
      await firstFailure.promise;
    });
    await act(async () => renderStudy(true));
    await act(async () => { await wait(350); });
    assert.equal(currentReads, 2, "the retry delay must stop while Study is covered");
    await act(async () => renderStudy());
    await act(async () => {
      assert.equal((await timedOut.promise).name, "TimeoutError");
    });
    assert.match(main.querySelector(".study-board-wait").textContent, /Reconnecting to Study/);
    assert.equal(main.querySelector('[role="alert"]'), null);
    assert.equal(nextCommands, 0, "an unresolved Current must not issue Next");
    await act(async () => { await recovered.promise; });
    assert.match(main.textContent, /Reveal answer/);
    assert.equal(currentReads, 4);
    assert.equal(peak, 1);
    assert.equal(nextCommands, 0, "a retained attempt resumes despite unavailable counts and corrections");

    await act(async () => root.render(null));
    contextMode = true;
    await act(async () => renderStudy());
    await act(async () => { await contextRetry.promise; });
    await act(async () => renderStudy(true));
    assert.equal(contextReads, 2);
    await act(async () => renderStudy());
    await act(async () => { await contextExhausted.promise; });
    assert.match(main.querySelector('[role="alert"]').textContent, /Study can’t reconnect/);
    assert.equal(contextReads, 4);
    assert.equal(nextCommands, 0, "an unavailable Context must not issue Next");

    const retry = () => main.querySelector('[role="alert"] button').click();
    await act(async () => {
      document.hidden = true;
      document.dispatchEvent(new window.Event("visibilitychange"));
      window.dispatchEvent(new window.Event("online"));
    });
    assert.equal(contextReads, 4, "reconnecting while hidden must not issue a read");
    await act(async () => {
      document.hidden = false;
      document.dispatchEvent(new window.Event("visibilitychange"));
      window.dispatchEvent(new window.Event("online"));
    });
    assert.match(main.querySelector('[role="alert"]').textContent, /Context failed/);
    await act(async () => { await wait(350); });
    assert.equal(contextReads, 5, "a different 503 code must not retry automatically");
    assert.equal(nextCommands, 0);

    await act(async () => retry());
    await act(async () => { await contextRecovered.promise; });
    assert.equal(contextReads, 7);
    assert.equal(nextCommands, 1);
    assert.match(main.querySelector(".study-board-wait").textContent, /Checking for study cards/);
    await act(async () => { nextReply.resolve(Response.json(prompt)); });
    assert.match(main.textContent, /Reveal answer/);

    await act(async () => root.render(null));
    waitForUnmount = true;
    await act(async () => renderStudy());
    const finalSignal = await unmountRequest.promise;
    await act(async () => root.render(null));
    assert.equal(finalSignal.aborted, true, "unmount must cancel the in-flight delivery");
  } finally {
    await act(async () => root.unmount());
    for (const [key, value] of Object.entries(previous)) {
      if (value === undefined) delete globalThis[key];
      else globalThis[key] = value;
    }
  }
});
