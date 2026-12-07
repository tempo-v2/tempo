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
