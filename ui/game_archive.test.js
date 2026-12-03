import assert from "node:assert/strict";
import { test } from "node:test";
import { observeGameArchive } from "./src/game_archive.js";
import { decodeGameJobs } from "./src/game_job_status.js";

const nextTurn = () => new Promise(resolve => setImmediate(resolve));

function archiveResponse(basis, rows) {
  const headers = { "x-tempo-archive-basis": basis };
  return rows ? Response.json(rows, { headers }) : new Response(null, { status: 204, headers });
}

test("archive polling checks the owned basis and never mixes pages", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const doc = Object.assign(new EventTarget(), { hidden: false });
  globalThis.document = doc;
  const read = [];
  t.mock.method(globalThis, "fetch", (path, options) => new Promise((resolve, reject) => {
    read.push({ path, resolve, reject, signal: options.signal, cache: options.cache });
    options.signal.addEventListener("abort", () => reject(options.signal.reason), { once: true });
  }));
  const firstPage = Array.from({ length: 50 }, (_, n) => ({ id: "game-" + n }));
  let list;
  const archive = observeGameArchive(next => { list = next; });
  t.after(() => {
    archive.close();
    delete globalThis.document;
  });

  assert.equal(read[0].path, "/api/games");
  assert.equal(read[0].cache, "no-store");
  read[0].resolve(archiveResponse("first", firstPage));
  await nextTurn();

  void archive.load(true);
  assert.equal(read[1].path, "/api/games?after=game-49");
  read[1].resolve(archiveResponse("first", [{ id: "older" }]));
  await nextTurn();
  assert.equal(list.rows.at(-1).id, "older");
  assert.equal(list.more, false);

  t.mock.timers.tick(5000);
  assert.equal(read[2].path, "/api/games?known_basis=first");
  read[2].resolve(archiveResponse("first"));
  await nextTurn();
  assert.equal(list.rows.at(-1).id, "older");
  assert.equal(list.more, false);

  t.mock.timers.tick(5000);
  read[3].reject(new Error("reader busy"));
  await nextTurn();
  assert.equal(list.rows.at(-1).id, "older");
  assert.equal(list.error, null);

  t.mock.timers.tick(5000);
  read[4].resolve(archiveResponse("second", firstPage));
  await nextTurn();
  assert.equal(list.rows.length, 50);
  assert.equal(list.more, true);

  void archive.load(true);
  read[5].resolve(archiveResponse("third", [{ id: "changed-pagination" }]));
  await nextTurn();
  assert.equal(list.rows.length, 50);
  assert.equal(read[6].path, "/api/games?known_basis=second");
  const replaced = [{ id: "fresh-page" }];
  read[6].resolve(archiveResponse("third", replaced));
  await nextTurn();
  assert.deepEqual(list.rows, replaced);

  t.mock.timers.tick(5000);
  const interrupted = read[7];
  doc.hidden = true;
  doc.dispatchEvent(new Event("visibilitychange"));
  assert.equal(interrupted.signal.aborted, true);
  await nextTurn();
  t.mock.timers.tick(15000);
  assert.equal(read.length, 8);
  doc.hidden = false;
  doc.dispatchEvent(new Event("visibilitychange"));
  assert.equal(read[8].path, "/api/games?known_basis=third");
  archive.close();
  assert.equal(read[8].signal.aborted, true);
  await nextTurn();
  t.mock.timers.tick(15000);
  assert.equal(read.length, 9);
});

test("malformed optional job status never replaces a valid Games projection", () => {
  const job = {
    id: 1, provider: "archive", operation: "scan", status: "running",
    added: 2, existing: 0, rejected: 0, found: 1, error: null,
  };
  let jobs = decodeGameJobs([job]);
  for (const bad of [
    { rows: [job] },
    [null],
    [{ ...job, id: {} }],
    [job, job],
    [{ ...job, status: { current: "running" } }],
    [{ ...job, found: [] }],
    [{ ...job, error: { message: "failed" } }],
  ]) {
    assert.throws(() => { jobs = decodeGameJobs(bad); }, /incomplete game job status/);
    assert.deepEqual(jobs, [job]);
  }
  jobs = decodeGameJobs([{ ...job, status: "failed", error: "Archive scan failed" }]);
  assert.equal(jobs[0].status, "failed");
});
