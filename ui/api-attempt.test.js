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


test("a disposable read holds its operation through ignored aborts and partial decoding", async t => {
  const headers = Promise.withResolvers(), decoded = Promise.withResolvers();
  const requests = [];
  t.mock.method(globalThis, "fetch", async (path, request) => {
    if (path === "/api/status") return Response.json({ ready: true });
    requests.push(request);
    if (requests.length === 1) return headers.promise;
    if (requests.length === 2) return { ok: true, json: () => decoded.promise };
    return Response.json({ dataset: "active" });
  });
  const owner = new AbortController();
  const cancelled = readView("context?filter=one", owner.signal);
  owner.abort();
  await assert.rejects(cancelled, { name: "AbortError" });
  await assert.rejects(readView("context?filter=two", undefined, 10), { name: "TimeoutError" });
  assert.equal(requests.length, 1, "changing filters cannot bypass held headers");
  assert.equal(requests[0].signal.aborted, true);
  headers.resolve(Response.json({ dataset: "obsolete" }));
  await assert.rejects(readView("context", undefined, 30), { name: "TimeoutError" });
  assert.equal(requests[1].signal.aborted, true);
  const latest = readView("context");
  assert.deepEqual(await readView("status"), { ready: true });
  assert.equal(requests.length, 2, "unresolved decoder still occupies the operation");
  decoded.resolve({ dataset: "obsolete" });
  assert.deepEqual(await latest, { dataset: "active" });
  assert.equal(requests.length, 3);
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

for (const archive of [false, true]) {
  test("discarded response keeps late headers reserved for " + (archive ? "Games archive" : "API"), async t => {
    const { observeGameArchive } = await import("./src/game_archive.js");
    const original = Object.getOwnPropertyDescriptor(globalThis, "document");
    Object.defineProperty(globalThis, "document", {value:new EventTarget(), configurable:true});
    const headers = Promise.withResolvers(), cleanup = Promise.withResolvers();
    let calls = 0, cancelled = 0, closed = 0, stream;
    t.mock.method(globalThis, "fetch", async path => {
      if (path === "/api/context") return Response.json({ dataset:"active" });
      if (++calls === 1) {
        await headers.promise;
        return new Response(new ReadableStream({
          start(controller) { stream = controller; },
          async cancel() { cancelled++; await cleanup.promise; closed++; },
        }));
      }
      return Response.json([], {headers:{"x-tempo-archive-basis":"current"}});
    });
    const owner = new AbortController();
    const first = archive ? observeGameArchive(() => {}) : readView("games/jobs", owner.signal);
    let next;
    try {
      assert.equal(calls, 1);
      if (archive) first.close();
      else {
        owner.abort();
        await assert.rejects(first, {name:"AbortError"});
      }
      headers.resolve();
      next = archive ? observeGameArchive(() => {}) : readView("games/jobs");
      assert.deepEqual(await readView("context"), {dataset:"active"});
      await new Promise(resolve => setImmediate(resolve));
      assert.deepEqual({calls,cancelled,closed}, {calls:1,cancelled:1,closed:0});
      cleanup.resolve();
      await new Promise(resolve => setImmediate(resolve));
      if (!archive) assert.deepEqual(await next, []);
      assert.deepEqual({calls,closed}, {calls:2,closed:1});
    } finally {
      first.close?.();
      next?.close?.();
      headers.resolve();
      cleanup.resolve();
      if (!cancelled) stream?.close();
      if (original) Object.defineProperty(globalThis, "document", original);
      else delete globalThis.document;
    }
  });
}
