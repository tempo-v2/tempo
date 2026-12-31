import assert from "node:assert/strict";
import { test } from "node:test";
import { commandAttempt, readView } from "./src/api.js";

test("command attempt bounds both headers and body and permits exact retry", async t => {
  const bodies = [];
  let calls = 0;
  t.mock.method(globalThis, "fetch", async (_, request) => {
    bodies.push(request.body);
    calls++;
    if (calls === 1) return new Promise(() => {});
    if (calls === 2) return { ok: true, json: () => new Promise(() => {}) };
    return Response.json({ accepted: true });
  });
  const command = { request: "retained", dataset: "one" };
  for (let i = 0; i < 2; i++) {
    await assert.rejects(commandAttempt("test", command, 10), { name: "TimeoutError" });
  }
  assert.deepEqual(await commandAttempt("test", command, 50), { accepted: true });
  assert.deepEqual(bodies, Array(3).fill(JSON.stringify(command)));
});


test("a disposable read releases ignored headers and body on cancellation or deadline", async t => {
  let calls = 0;
  const requests = [];
  t.mock.method(globalThis, "fetch", async (_, request) => {
    requests.push(request);
    calls++;
    if (calls === 1) return new Promise(() => {});
    if (calls === 2) return { ok: true, json: () => new Promise(() => {}) };
    return Response.json({ dataset: "active" });
  });
  const owner = new AbortController();
  const cancelled = readView("context", owner.signal);
  owner.abort();
  await assert.rejects(cancelled, { name: "AbortError" });
  await assert.rejects(readView("context", undefined, 10), { name: "TimeoutError" });
  assert.equal(requests[1].signal.aborted, true);
  assert.deepEqual(await readView("context"), { dataset: "active" });
});

test("visibility changes wait for an aborted body without holding unrelated deliveries", async t => {
  const { visibleRead, readViewWithRetry } = await import("./src/api.js");
  const page = new EventTarget();
  page.hidden = false;
  const original = Object.getOwnPropertyDescriptor(globalThis, "document");
  Object.defineProperty(globalThis, "document", { value: page, configurable: true });
  t.after(() => {
    stop();
    if (original) Object.defineProperty(globalThis, "document", original);
    else delete globalThis.document;
  });
  let release, count = 0, live = 0, peak = 0;
  const rendered = [];
  t.mock.method(globalThis, "fetch", async path => {
    if (path === "/api/context") return Response.json({dataset: "active"});
    count++;
    return { ok: true, json: async () => {
      peak = Math.max(peak, ++live);
      try {
        if (count === 1) return await new Promise(resolve => { release = resolve; });
        return { revision: 2 };
      } finally { live--; }
    }};
  });
  const stop = visibleRead(async signal => {
    try {
      const view = await readViewWithRetry("settings/learning", signal);
      if (!signal.aborted) rendered.push(view.revision);
    } catch (error) {
      if (!signal.aborted) throw error;
    }
  }, undefined, { refreshOnReturn: true });
  const tick = () => new Promise(resolve => setImmediate(resolve));
  await tick();
  for (let i = 0; i < 10; i++) {
    for (const hidden of [true, false]) {
      page.hidden = hidden;
      page.dispatchEvent(new Event("visibilitychange"));
      await tick();
    }
  }
  assert.deepEqual(await readView("context"), { dataset: "active" });
  const pending = { count, peak, rendered: rendered.slice() };
  release({ revision: 1 });
  await tick();
  assert.deepEqual(pending, {count: 1, peak: 1, rendered: []});
  assert.deepEqual({count, live, rendered}, {count: 2, live: 0, rendered: [2]});
});
