const { spawnFixture, stopFixture } = require("./qualification_process.cjs");
// Native companion, installed UI build and disposable database.
const assert = require("node:assert/strict");
const { execFileSync, spawn } = require("node:child_process");
const { once } = require("node:events");
const { mkdtemp, rm, stat, writeFile } = require("node:fs/promises");
const path = require("node:path");
const { createInterface } = require("node:readline");
const { setTimeout: delay } = require("node:timers/promises");
const { chromium } = require("playwright-core");

const original = '[FEN "6k1/6p1/5P1p/8/5K2/3Q3P/1rp4n/8 w - - 0 1"]\n\n1. fxg7 c1=Q+ *';
const correctedFen = "6k1/6P1/7p/8/5K2/3Q3P/1rp4n/8 b - - 0 1";

async function waitFor(check) {
  for (let tries = 0; tries < 60; tries++) {
    if (await check()) return;
    await delay(100);
  }
  throw new Error("Tempo did not become ready");
}

async function qualify() {
  const bin = process.argv[2];
  const workerBin = process.argv[3];
  const stockfish = process.argv[4];
  assert.ok(bin && workerBin && stockfish, "Usage: qualify_tactic_import.cjs TEMPO TACTIC_WORKER STOCKFISH");
  const arena = await mkdtemp("/tmp/tvp-");
  const db = path.join(arena, "fixture.sqlite3");
  const seed = path.join(arena, "solver-first.json");
  let server;
  let worker;
  let browser;

  async function serve() {
    const child = spawnFixture(bin, ["serve", db, "0"]);
    server = child;
    const lines = createInterface({ input: child.stdout });
    const [line] = await Promise.race([
      once(lines, "line", { signal: AbortSignal.timeout(10000) }),
      once(child, "exit").then(([code]) => { throw new Error(`Tempo exited with ${code}`); }),
    ]);
    return line.match(/http:\/\/127\.0\.0\.1:\d+$/)[0];
  }

  try {
    const fifo = path.join(arena, "named-pipe");
    execFileSync("mkfifo", [fifo]);
    assert.throws(() => execFileSync(bin, ["import-content", db, "tactic", fifo], {
      stdio: "pipe", timeout: 2000,
    }), (error) => JSON.parse(error.stdout).verdict === "invalid_solution");

    await serve();
    await waitFor(async () => (await stat(path.join(arena, "fixture.tq", "io")).catch(() => null))?.isSocket());
    await stopFixture(server);

    await writeFile(seed, JSON.stringify({
      name: "Already normalized",
      pgn: `[FEN "${correctedFen}"]\n\n1... c1=Q+ *`,
    }));
    const args = ["import-content", db, "tactic", seed];
    assert.throws(() => execFileSync(bin, args, { stdio: "pipe" }), (error) => {
      return JSON.parse(error.stdout).verdict === "unavailable";
    });
    worker = spawnFixture(workerBin, ["watch", db, stockfish]);
    await waitFor(async () => (await stat(path.join(arena, "fixture.tq", "engine")).catch(() => null))?.isSocket());
    const locked = spawn("python3", ["-c",
      "import sqlite3, sys; db=sqlite3.connect(sys.argv[1]); db.execute('PRAGMA journal_mode=DELETE'); db.execute('BEGIN EXCLUSIVE'); print('locked', flush=True); sys.stdin.read(); db.rollback(); db.execute('PRAGMA journal_mode=WAL')",
      db,
    ]);
    locked.stderr.pipe(process.stderr);
    try {
      const [ready] = await once(createInterface({ input: locked.stdout }), "line",
        { signal: AbortSignal.timeout(5000) });
      assert.equal(ready, "locked");
      assert.throws(() => execFileSync(bin, args, { stdio: "pipe", timeout: 2000 }), (error) =>
        JSON.parse(error.stdout).verdict === "unavailable");
    } finally {
      const released = once(locked, "exit");
      locked.stdin.end();
      const [code] = await released;
      assert.equal(code, 0, "Restore fixture WAL mode after the lock probe");
    }
    const id = execFileSync(bin, args, { encoding: "utf8" }).trim();
    assert.match(id, /^[0-9a-f]{64}$/);
    const origin = await serve();
    const request = (route, data) => fetch(`${origin}/api/${route}`, data === undefined ? {} : {
      method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(data),
    });
    await waitFor(async () => (await request("health")).ok);
    const seeded = (await (await request("tactics")).json()).find((row) => row.id === id);
    assert.deepEqual(seeded.route, { fen: correctedFen, moves: ["c2c1q"] });

    browser = await chromium.launch({ executablePath: process.env.TEMPO_QUALIFY_CHROME });
    const page = await browser.newPage();
    const capture = page.locator("header").getByRole("button", { name: "Capture", exact: true });
    const dialog = page.getByRole("dialog", { name: "Capture puzzle" });
    const editor = dialog.getByRole("textbox", { name: "Puzzle PGN or Lichess puzzle ID" });
    const form = dialog.locator("form");
    const save = dialog.getByRole("button", { name: "Save puzzle" });
    const route = "**/api/tactics/capture";
    const deliveries = [];
    page.on("request", (request) => {
      if (request.method() === "POST" && request.url().endsWith("/api/tactics/capture")) {
        deliveries.push(request.postDataJSON());
      }
    });
    // Keep the CLI card unissued until the real Capture binds its solution.
    let mountedNext = 0;
    await page.route("**/api/study/next", (route) => {
      mountedNext++;
      return route.fulfill({ json: null });
    });
    await page.goto(origin);
    await capture.click();
    const beforeSpace = mountedNext;
    await page.keyboard.press("Space");
    assert.equal(mountedNext, beforeSpace, "Capture overlays must suspend Study's Space shortcut");
    const oneMove = `[FEN "${correctedFen}"]\n\n1... c1=Q+ *`;
    const previewed = page.waitForResponse((reply) => reply.url().endsWith("/api/tactics/import-options"));
    await editor.fill(oneMove);
    const options = await (await previewed).json();
    assert.equal(options.format, "generic_pgn");
    assert.deepEqual(options.starts.map(({ setup }) => setup), [false]);
    await dialog.getByText("Reading puzzle start…", { exact: true }).waitFor({ state: "hidden" });
    assert.equal(await save.isDisabled(), true, "A single start does not supply the solver's choice");
    const solverFirst = dialog.getByRole("radio", { name: "The solver plays the first move" });
    assert.equal(await solverFirst.isChecked(), false);
    await form.evaluate((element) => element.requestSubmit());
    await delay(300);
    assert.equal(deliveries.length, 0, "An unconfirmed preview must not submit the engine-checking command");
    const receiptCount = () => Number(execFileSync("python3", ["-c",
      "import sqlite3, sys; print(sqlite3.connect(sys.argv[1]).execute('SELECT count(*) FROM tactic_capture_receipts').fetchone()[0])",
      db,
    ], { encoding: "utf8" }));
    assert.equal(receiptCount(), 0);
    await solverFirst.check();
    const editedPreview = page.waitForResponse((reply) => reply.url().endsWith("/api/tactics/import-options"));
    await editor.fill(oneMove.replace("c1=Q+", "c1=Q+ {Updated draft}"));
    await editedPreview;
    await dialog.getByText("Reading puzzle start…", { exact: true }).waitFor({ state: "hidden" });
    assert.equal(await solverFirst.isChecked(), false, "Editing the PGN clears its prior choice");
    assert.equal(await save.isDisabled(), true);
    await dialog.getByText("Import options", { exact: true }).click();
    await dialog.getByLabel("Import format").selectOption("lichess_pgn");
    assert.equal(await save.isDisabled(), true, "A format override does not supply the solver's choice");
    assert.equal(await solverFirst.isChecked(), false);
    await form.evaluate((element) => element.requestSubmit());
    await delay(300);
    assert.equal(deliveries.length, 0);
    assert.equal(receiptCount(), 0);
    await solverFirst.check();
    await dialog.getByText("Black to move", { exact: true }).waitFor();
    const ordinarySaved = page.waitForResponse((reply) => reply.url().endsWith("/api/tactics/capture"));
    await save.click();
    const ordinaryReceipt = await ordinarySaved;
    assert.equal(ordinaryReceipt.status(), 200, await ordinaryReceipt.text());
    assert.deepEqual((await ordinaryReceipt.json()).puzzle.route, seeded.route);
    assert.equal(deliveries.length, 1);
    assert.equal(deliveries[0].input.format, "lichess_pgn");
    assert.equal(deliveries[0].input.first_move_is_setup, false);
    assert.equal(receiptCount(), 1);
    const toast = dialog.locator(".ui-toast-message").filter({ hasText: /^Puzzle saved$/ });
    await toast.waitFor();
    assert.ok(await toast.evaluate(element => {
      const box = element.getBoundingClientRect();
      return getComputedStyle(element.parentElement).position === "fixed" &&
        box.left >= 0 && box.right <= innerWidth && box.bottom <= innerHeight;
    }));
    await toast.waitFor({ state: "detached" });
    assert.ok(await dialog.getByRole("button", { name: "View in Puzzle library" }).isVisible());
    await editor.fill(original);
    await dialog.getByText("White to move", { exact: true }).waitFor();
    const rejected = page.waitForResponse((reply) => reply.url().endsWith("/api/tactics/capture"));
    await save.click();
    const refusal = await rejected;
    assert.equal(refusal.status(), 422, await refusal.text());
    assert.equal((await refusal.json()).code, "capture_setup_mismatch");
    await dialog.getByText("Proposed start: black to play c2c1q").waitFor();
    assert.equal(await editor.inputValue(), original);
    assert.equal(await editor.isEditable(), true);
    await dialog.getByRole("button", { name: "Close", exact: true }).click();
    await page.reload();
    await capture.click();
    await dialog.getByText("Proposed start: black to play c2c1q").waitFor();
    assert.equal(await editor.inputValue(), original);
    assert.equal(await editor.isEditable(), true);
    await dialog.getByRole("button", { name: "Use proposed start" }).click();
    await dialog.getByText("Black to move", { exact: true }).waitFor();
    await dialog.getByText("The setup move was fxg7.", { exact: true }).waitFor();

    let command;
    let accepted;
    let intercepted;
    const wasIntercepted = new Promise((resolve) => { intercepted = resolve; });
    await page.route(route, async (intercept) => {
      command = intercept.request().postDataJSON();
      const reply = await intercept.fetch();
      accepted = await reply.json();
      await intercept.abort();
      intercepted(reply.status());
    }, { times: 1 });
    await save.click();
    assert.equal(await wasIntercepted, 200, JSON.stringify(accepted));
    assert.equal(command.input.first_move_is_setup, true);
    assert.equal(accepted.id, id);
    assert.deepEqual(accepted.puzzle.route, seeded.route);

    const retry = dialog.getByRole("button", { name: "Retry save" });
    await retry.waitFor();
    await stopFixture(worker, { expectSigterm: true });
    worker = undefined;
    await dialog.getByRole("button", { name: "Close", exact: true }).click();
    await capture.click();
    await retry.waitFor();
    const receiptPath = `/api/tactics/capture-receipts/${command.request}`;
    const replayRequest = page.waitForRequest((req) => new URL(req.url()).pathname === receiptPath);
    const replayResponse = page.waitForResponse((reply) => new URL(reply.url()).pathname === receiptPath);
    await retry.click();
    assert.equal(new URL((await replayRequest).url()).searchParams.get("dataset"), command.dataset);
    const replay = await replayResponse;
    assert.equal(replay.status(), 200);
    assert.deepEqual(await replay.json(), accepted);
    await dialog.getByText("Puzzle saved", { exact: true }).waitFor();
    await dialog.getByRole("button", { name: "View in Puzzle library" }).click();
    await dialog.waitFor({ state: "hidden" });
    await page.getByRole("heading", { name: accepted.puzzle.name, exact: true }).waitFor();
    await page.locator(".tempo-board[data-orientation=black]").waitFor();
    assert.equal(await page.locator(".tempo-board[data-orientation=black]").getAttribute("data-fen"), correctedFen);

    let issued;
    await waitFor(async () => {
      issued = await (await request("study/next", { after: null })).json();
      return issued?.attempt !== undefined;
    });
    assert.equal(issued.fen, correctedFen);
    assert.equal(issued.color, "black");
    assert.ok(issued.puzzle.play);
    const graded = await request("study/puzzle-move", {
      dataset: issued.dataset, play: issued.puzzle.play, step: 0, played: "c2c1q",
    });
    assert.equal(graded.status, 200, await graded.clone().text());
    assert.equal((await graded.json()).result.rating, "Good");
    await capture.click();
    await editor.fill("00008");
    await page.route("**/api/tactics/capture/lichess", route => route.abort(), { times: 1 });
    await save.click();
    await retry.waitFor();
    await page.route("**/api/tactics/capture/lichess", route => route.fulfill({
      status: 502, json: { code: "capture_lookup_failed", error: "Lookup fixture is unavailable." },
    }), { times: 1 });
    await retry.click();
    await dialog.getByText("Lookup fixture is unavailable.").waitFor();
    assert.equal(await editor.inputValue(), "00008");
    assert.equal(await editor.isEditable(), true);

    await page.route("**/api/tactics/import-options", route => route.fulfill({
      status: 503, json: { error: "Fixture preview is unavailable." },
    }), { times: 1 });
    if (!(await dialog.locator("details").evaluate(element => element.open))) {
      await dialog.getByText("Import options", { exact: true }).click();
    }
    await editor.fill(original);
    await dialog.getByText("Fixture preview is unavailable.").waitFor();
    assert.equal(await save.isDisabled(), true);
    await dialog.getByLabel("Import format").selectOption("generic_pgn");
    assert.equal(await save.isDisabled(), true);
    await dialog.getByRole("button", { name: "Retry preview" }).click();
    await dialog.getByText("White to move", { exact: true }).waitFor();
    assert.equal(await save.isEnabled(), true, "Mechanical preview works while Stockfish is stopped");

    await dialog.getByRole("button", { name: "Close", exact: true }).click();
    await page.locator("header button:focus").filter({ hasText: "Capture" }).waitFor();
    await page.setViewportSize({ width: 390, height: 844 });
    await capture.click();
    assert.ok((await dialog.boundingBox()).width < 390);
    await page.keyboard.press("Escape");
    await dialog.waitFor({ state: "hidden" });
    console.log("Verified CLI solver-first publication, Capture suggestion, exactly-once correction, browser receipt replay and engine-independent Study.");
  } finally {
    const cleanup = await Promise.allSettled([
      browser?.close(), stopFixture(worker, { expectSigterm: true }), stopFixture(server),
    ]);
    await rm(arena, { recursive: true, force: true });
    const failures = cleanup.filter(item => item.status === "rejected").map(item => item.reason);
    if (failures.length) throw new AggregateError(failures, "Fixture cleanup failed");
  }
}

qualify().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
