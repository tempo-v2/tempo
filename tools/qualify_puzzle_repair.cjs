const { spawnFixture, stopFixture } = require("./qualification_process.cjs");
// Exercise the mounted Study journal across a real stopped database repair.
const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const { once } = require("node:events");
const { mkdtemp, rm, writeFile } = require("node:fs/promises");
const path = require("node:path");
const { createInterface } = require("node:readline");
const { setTimeout: delay } = require("node:timers/promises");
const { chromium } = require("playwright-core");

const oldCapture = "capture:d857423940ea0ceaba453ed99e0747893d1bfe38334bbae8ddf5aa817a6e9541";
const moveRoute = "**/api/study/puzzle-move";

async function until(check) {
  for (let attempt = 0; attempt < 80; attempt++) {
    if (await check()) return;
    await delay(100);
  }
  throw new Error("The expected Study or journal state did not arrive.");
}

async function move(page, squares, color) {
  const board = page.locator("cg-board");
  await board.scrollIntoViewIfNeeded();
  const bounds = await board.boundingBox();
  for (const square of squares) {
    const file = square.charCodeAt(0) - 97;
    const rank = Number(square[1]) - 1;
    const x = bounds.x + (color === "white" ? file + 0.5 : 7.5 - file) * bounds.width / 8;
    const y = bounds.y + (color === "white" ? 7.5 - rank : rank + 0.5) * bounds.height / 8;
    await page.mouse.click(x, y);
  }
}

function journal(page, writes = []) {
  return page.evaluate(async (writes) => {
    return new Promise((resolve, reject) => {
      const opened = indexedDB.open("tempo-puzzle-command-journal", 1);
      opened.onerror = () => reject(opened.error);
      opened.onsuccess = () => {
        const db = opened.result;
        const tx = db.transaction("pending", writes.length ? "readwrite" : "readonly");
        const store = tx.objectStore("pending");
        for (const [key, value] of writes) store.add(value, key);
        const keys = store.getAllKeys();
        tx.oncomplete = () => { db.close(); resolve(keys.result); };
        tx.onabort = () => { db.close(); reject(tx.error); };
      };
    });
  }, writes);
}

async function qualify() {
  const [predecessor, candidate, candidateTests] = process.argv.slice(2);
  assert.ok(predecessor && candidate && candidateTests,
    "Usage: qualify_puzzle_repair.cjs SCHEMA37_TEMPO CANDIDATE_TEMPO CANDIDATE_TEST_BINARY");
  const arena = await mkdtemp("/tmp/tpr-");
  const db = path.join(arena, "repair.sqlite3");
  const manifestPath = path.join(arena, "manifest.json");
  let server;
  let servingPredecessor;
  let browser;

  async function serve(binary, port) {
    const env = { ...process.env };
    delete env.TEMPO_LEAN_WEB_ORIGIN;
    delete env.TEMPO_LEAN_WEB_TAILSCALE_LOGIN;
    servingPredecessor = binary === predecessor;
    server = spawnFixture(binary, ["serve", db, port], { env });
    const output = createInterface({ input: server.stdout });
    const [line] = await Promise.race([
      once(output, "line", { signal: AbortSignal.timeout(10000) }),
      once(server, "exit").then(([code]) => { throw new Error(`Tempo exited with ${code}`); }),
    ]);
    return line.match(/http:\/\/127\.0\.0\.1:\d+$/)[0];
  }

  try {
    execFileSync(candidateTests, ["puzzle_repair::tests::browser_repair_predecessor_fixture", "--exact"], {
      env: { ...process.env, TEMPO_REPAIR_BROWSER_FIXTURE: db },
      stdio: "inherit",
      timeout: 15000,
    });
    const origin = await serve(predecessor, "0");
    async function readStudy() {
      const response = await fetch(`${origin}/api/study`);
      if (!response.ok) throw new Error(await response.text());
      return response.json();
    }
    const old = await readStudy();
    assert.equal(old.puzzle.puzzle, oldCapture);
    assert.equal(old.puzzle.color, "black");

    browser = await chromium.launch({ executablePath: process.env.TEMPO_QUALIFY_CHROME });
    const page = await browser.newPage();
    await page.goto(origin);
    let loseDelivery;
    const acceptedWithoutDelivery = new Promise(resolve => { loseDelivery = resolve; });
    await page.route(moveRoute, async (route) => {
      const request = route.request().postDataJSON();
      const response = await route.fetch();
      const accepted = await response.json();
      await route.abort();
      loseDelivery({ request, accepted, status: response.status() });
    }, { times: 1 });
    await move(page, ["g4", "h3"], "black");
    const accepted = await Promise.race([
      acceptedWithoutDelivery,
      delay(10000, undefined, { ref: false }).then(() => { throw new Error("The predecessor browser did not submit the move."); }),
    ]);
    assert.equal(accepted.status, 200, JSON.stringify(accepted.accepted));
    assert.equal(accepted.accepted.step, 2);
    const { dataset, play } = accepted.request;
    const acceptedKey = ["study", dataset, "move", play, 0, "g4h3"];
    await until(async () => (await journal(page)).some(key => JSON.stringify(key) === JSON.stringify(acceptedKey)));

    // Seed a persisted predecessor command that never reached the writer, and
    // another controller's command that this Study mount has no authority over.
    const stale = { kind: "move", intent: { dataset, play, step: 2, played: "e8d8" }, issuedFen: accepted.accepted.fen };
    const staleKey = ["study", dataset, "move", play, 2, "e8d8"];
    const unrelated = { kind: "move", intent: { dataset, play: play + 1, step: 0, played: null } };
    const unrelatedKey = ["tactics", dataset, "move", play + 1, 0, "reveal"];
    const captureKey = ["capture", dataset];
    const historicCapture = {
      dataset, request: "00000000-0000-4000-8000-000000000014",
      input: {
        pgn: '[FEN "q3kbnr/6pp/1p6/1Np5/4PPb1/8/PP1P3P/R1B1K1NR b KQk - 0 1"]\n\n'
          + "1... Bh3 2. Nc7+ Kd8 3. Nxa8 {" + "x".repeat(1600000) + "} *",
        first_move_is_setup: false,
      },
    };
    const oldCaptureReply = await fetch(`${origin}/api/tactics/capture`, {
      method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(historicCapture),
    });
    assert.equal(oldCaptureReply.status, 200, await oldCaptureReply.clone().text());
    const oldCaptureReceipt = await oldCaptureReply.json();
    assert.equal(oldCaptureReceipt.id, oldCapture.split(":")[1]);
    await journal(page, [[staleKey, stale], [unrelatedKey, unrelated], [captureKey, historicCapture]]);

    await stopFixture(server, { requireAcknowledgement: !servingPredecessor });
    server = undefined;
    execFileSync(candidate, ["migrate-games", db], { timeout: 15000 });
    const dryRun = execFileSync(candidate, ["repair-captured-puzzles", db, "dry-run"], { timeout: 15000 });
    const manifest = JSON.parse(dryRun);
    assert.equal(manifest.complete, false);
    assert.equal(manifest.entries[0].active.step, 2);
    await writeFile(manifestPath, dryRun);
    const repair = JSON.parse(execFileSync(candidate, ["repair-captured-puzzles", db, "apply", manifestPath], { timeout: 15000 }));
    assert.equal(repair.length, 4);
    const corrected = manifest.entries.map(entry => entry.corrected);
    assert.equal(await serve(candidate, new URL(origin).port), origin);
    assert.equal(await readStudy(), null);

    const recovery = [];
    let staleTransient = true;
    await page.route(moveRoute, async (route) => {
      const body = route.request().postDataJSON();
      if (body.step === 2 && staleTransient) {
        staleTransient = false;
        recovery.push({ body, status: 503 });
        return route.fulfill({ status: 503, json: { error: "Temporary repair-test delivery failure" } });
      }
      const response = await route.fetch();
      recovery.push({ body, status: response.status(), json: await response.json() });
      await route.fulfill({ response });
    });
    await page.reload();
    const retrySaved = page.getByRole("button", { name: "Retry saved command", exact: true });
    await retrySaved.waitFor();
    await page.getByRole("status").filter({ hasText: "A saved Study command is still pending." }).waitFor();
    await page.getByRole("button", { name: "Reveal answer", exact: true }).and(page.locator(":enabled")).waitFor();
    let next;
    await until(async () => (next = await readStudy()) !== null);
    assert.equal(next.puzzle.puzzle, corrected[0].puzzle);
    assert.equal(next.puzzle.fen, corrected[0].route.fen);
    assert.equal(next.puzzle.color, "white");
    assert.equal(next.puzzle.step, 0);
    assert.notEqual(next.attempt, old.attempt);
    assert.deepEqual(recovery, [
      { body: accepted.request, status: 200, json: accepted.accepted },
      { body: stale.intent, status: 503 },
    ]);
    assert.deepEqual(await journal(page), [captureKey, staleKey, unrelatedKey]);
    await retrySaved.click();
    await until(async () => recovery.length === 3);
    assert.deepEqual(recovery[2].body, stale.intent);
    assert.equal(recovery[2].status, 409);
    assert.equal(recovery[2].json.code, "stale_attempt");
    await until(async () => JSON.stringify(await journal(page)) === JSON.stringify([captureKey, unrelatedKey]));
    await retrySaved.waitFor({ state: "hidden" });
    const captureDialog = page.getByRole("dialog", { name: "Capture puzzle" });
    await page.locator("header").getByRole("button", { name: "Capture", exact: true }).click();
    let resentOversized = false;
    page.on("request", request => {
      if (new URL(request.url()).pathname === "/api/tactics/capture") resentOversized = true;
    });
    const captured = page.waitForResponse(reply => new URL(reply.url()).pathname.endsWith(
      `/api/tactics/capture-receipts/${historicCapture.request}`
    ));
    await captureDialog.getByRole("button", { name: "Retry save" }).click();
    assert.deepEqual(await (await captured).json(), oldCaptureReceipt);
    await captureDialog.getByText("Puzzle saved", { exact: true }).waitFor();
    await captureDialog.getByRole("button", { name: "View in Puzzle library", exact: true }).waitFor();
    assert.equal(resentOversized, false);
    await captureDialog.getByRole("button", { name: "Close", exact: true }).click();
    await until(async () => JSON.stringify(await journal(page)) === JSON.stringify([unrelatedKey]));

    assert.deepEqual(await readStudy(), next);
    console.log("Verified mounted Study replay of an old intermediate receipt, transient journal retention, permanent invalidation, oversized predecessor Capture receipt recovery, and corrected issuance after schema-37 repair.");
  } finally {
    await browser?.close();
    await stopFixture(server, { requireAcknowledgement: !servingPredecessor });
    await rm(arena, { recursive: true, force: true });
  }
}

qualify().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
