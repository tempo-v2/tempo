const { spawnFixture, stopFixture } = require("./qualification_process.cjs");
// Run against a disposable Lean database with the native engine companion.
const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const { once } = require("node:events");
const { mkdtemp, rm, stat } = require("node:fs/promises");
const net = require("node:net");
const path = require("node:path");
const { setTimeout: delay } = require("node:timers/promises");
const { chromium } = require("playwright-core");

const [tempo, workerBin, stockfish] = process.argv.slice(2).map(file => path.resolve(file));
assert.ok(tempo && workerBin && stockfish, "Usage: qualify_repertoire_consistency.cjs TEMPO WORKER STOCKFISH");

async function ready(check) {
  for (let tries = 0; tries < 150; tries++) {
    if (await check().then(Boolean).catch(() => false)) return;
    await delay(50);
  }
  throw new Error("Fixture service did not start");
}

async function main() {
  const directory = await mkdtemp("/tmp/trc-");
  const database = path.join(directory, "test.sqlite3");
  const socket = net.createServer().listen(0, "127.0.0.1");
  await once(socket, "listening");
  const port = socket.address().port;
  await new Promise(resolve => socket.close(resolve));
  const origin = "http://127.0.0.1:" + port;
  const env = { ...process.env };
  delete env.TEMPO_LEAN_WEB_ORIGIN;
  delete env.TEMPO_LEAN_WEB_TAILSCALE_LOGIN;
  const service = spawnFixture(tempo, ["serve", database, String(port), "--no-worker"], { env, stdio: "inherit" });
  let worker;
  let browser;
  const api = async (endpoint, body) => {
    const response = await fetch(origin + "/api/" + endpoint, body === undefined ? {} : {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });
    const result = await response.json();
    assert.ok(response.ok, endpoint + " " + JSON.stringify(result));
    return result;
  };
  const sql = statement => execFileSync("sqlite3", ["-batch", "-cmd", ".timeout 1000", database, statement],
    { encoding: "utf8" }).trim();
  try {
    await ready(() => api("health"));
    const opening = await api("openings", {
      name: "Queen knight path", color: "white",
      route: { fen: "", moves: ["g1f3", "b8c6", "e2e4", "e7e5"] },
    });
    const destination = { kind: "existing", repertoire_id: opening.id };
    await api("openings", {
      name: "Continuation to trim", color: "white", destination,
      route: { fen: "", moves: ["g1f3", "g8f6", "d2d4", "e7e5", "d4e5"] },
    });
    await api("openings", {
      name: "Continuation to preserve", color: "white", destination,
      route: { fen: "", moves: ["g1f3", "g8f6", "d2d4", "g7g6", "c2c4"] },
    });
    const unrelated = await api("openings", {
      name: "Unrelated repertoire", color: "white",
      route: { fen: "", moves: ["d2d4", "g8f6", "c2c4"] },
    });
    const target = sql("SELECT id FROM cards WHERE kind='opening' AND answers='[\"d2d4\"]' AND repertoire_id='" + opening.id + "'");
    assert.match(target, /^[a-f0-9]{64}$/);
    sql("INSERT INTO learning VALUES('" + target + "',3,4,10,100)");
    const learning = sql("SELECT * FROM learning ORDER BY card_id");
    // The addressed repertoire reader admits one request at a time.
    const authored = async () => {
      const routes = [];
      for (const id of [opening.id, unrelated.id]) {
        routes.push(...await api("openings/repertoires/" + encodeURIComponent(id) + "/white/lines"));
      }
      return routes;
    };
    const original = await authored();
    const dataset = (await api("context")).dataset;
    assert.equal((await fetch(origin + "/api/openings/consistency/context")).status, 404);
    const scope = { dataset, repertoire: opening.id, color: "white" };
    const report = await api("openings/consistency/scan", { selection: scope });
    const targetPair = report.pairs.find(pair => pair.replies.map(reply => reply.san).sort().join("/") === "d4/e4");
    assert.equal(targetPair.distance, 4);
    assert.equal(report.pairs.filter(pair => pair.replies.map(reply => reply.san).sort().join("/") === "d4/e4").length, 1);

    browser = await chromium.launch({ executablePath: process.env.TEMPO_QUALIFY_CHROME });
    const page = await browser.newPage({ viewport: { width: 1180, height: 850 } });
    let engineCalls = 0;
    let engineInFlight = 0;
    let engineMax = 0;
    page.on("request", req => {
      if (!req.url().endsWith("/consistency/engine")) return;
      engineCalls++;
      engineMax = Math.max(engineMax, ++engineInFlight);
    });
    const finished = req => { if (req.url().endsWith("/consistency/engine")) engineInFlight--; };
    page.on("requestfinished", finished);
    page.on("requestfailed", finished);
    await page.goto(origin);
    async function mountReview() {
      await page.getByRole("navigation", { name: "Main navigation" }).getByRole("button", { name: "Openings" }).click();
      // Library and Review each use the addressed repertoire reader.
      await page.getByRole("button", { name: "Browse moves in Queen knight path (white)", exact: true }).waitFor();
      await page.getByRole("navigation", { name: "Openings", exact: true })
        .getByRole("button", { name: "Review similar positions" }).click();
    }
    await mountReview();
    await page.getByLabel("Repertoire", { exact: true }).selectOption(opening.id + "/white");
    await page.getByRole("button", { name: "Scan repertoire" }).click();
    const pairList = page.getByRole("table", { name: "Position pairs" });
    await pairList.getByRole("button", { name: /d4 and e4|e4 and d4/ }).click();
    const pair = page.getByRole("region", { name: "Selected position pair" });
    await pair.getByText("1. Nf3 Nf6 2. d4", { exact: true }).waitFor();
    await pair.getByText("1. Nf3 Nc6 2. e4", { exact: true }).waitFor();
    assert.equal(engineCalls, 0);
    assert.equal(await pair.getByRole("heading", { name: /Position [12]/ }).count(), 2);

    await pair.getByRole("button", { name: "Check this pair with Stockfish" }).click();
    await pair.getByRole("heading", { name: "Stockfish unavailable" }).waitFor();
    worker = spawnFixture(workerBin, ["watch", database, stockfish], { env, stdio: "inherit" });
    await ready(() => stat(path.join(directory, "test.tq", "engine")));

    await pair.getByRole("button", { name: "Check this pair with Stockfish" }).click();
    await pair.getByText(/Stockfish depth 8/).first().waitFor({ timeout: 15000 });
    assert.equal(await pair.getByText(/Stockfish depth 8/).count(), 2);
    assert.equal(await pair.getByText(/Best legal move/).count(), 2);
    assert.equal(engineCalls, 2);
    assert.equal(engineMax, 1);
    await stopFixture(worker, { requireAcknowledgement: false });
    worker = null;

    await pair.getByRole("button", { name: "Preview e4 in both" }).click();
    const preview = page.getByRole("region", { name: "Replacement preview" });
    await preview.getByText("2 saved lines change.").waitFor();
    await preview.getByText("Continuation to trim", { exact: true }).waitFor();
    await preview.getByText("Continuation to preserve", { exact: true }).waitFor();
    await preview.getByText(/becomes illegal/).waitFor();
    assert.deepEqual(await authored(), original);
    assert.equal(sql("SELECT count(*) FROM gap_save_receipt"), "0");

    let failedCommand;
    await page.route("**/api/openings/consistency/save", async route => {
      const request = route.request().postDataJSON();
      const response = await route.fetch();
      assert.equal(response.status(), 200, await response.text());
      failedCommand = request;
      await route.abort("failed");
    }, { times: 1 });
    await preview.getByRole("button", { name: "Confirm and save" }).click();
    await page.getByRole("button", { name: "Retry the same save" }).waitFor();
    assert.ok(failedCommand?.command);
    assert.equal(sql("SELECT count(*) FROM gap_save_receipt"), "1");
    assert.equal(sql("SELECT * FROM learning ORDER BY card_id"), learning);
    assert.equal(sql("SELECT opening_retired FROM cards WHERE id='" + target + "'"), "1");
    const after = await authored();
    assert.equal(after.find(line => line.name === "Continuation to trim").route.moves.length, 4);
    assert.equal(after.find(line => line.name === "Continuation to preserve").route.moves.at(-1), "c2c4");
    assert.deepEqual(after.find(line => line.name === "Unrelated repertoire"),
      original.find(line => line.name === "Unrelated repertoire"));

    await page.reload();
    await mountReview();
    const retry = page.getByRole("button", { name: "Retry the same save" });
    await retry.waitFor();
    const outgoing = page.waitForRequest(req => req.url().endsWith("/consistency/save"));
    await retry.click();
    assert.deepEqual((await outgoing).postDataJSON(), failedCommand);
    await page.getByText(/Repertoire change saved/).waitFor();
    assert.deepEqual(await authored(), after);
    assert.equal(sql("SELECT count(*) FROM gap_save_receipt"), "1");
    const newReport = await api("openings/consistency/scan", { selection: scope });
    assert.ok(!newReport.pairs.some(pair => pair.address.positions.join("/") === targetPair.address.positions.join("/")));
    let pages;
    for (let index = 0; index < 12; index++) {
      const file = index % 6;
      const knight = (file || "") + "n" + (7 - file);
      const fen = `7k/8/${index < 6 ? `8/${knight}` : `${knight}/8`}/8/8/8/KR6 w - - 0 1`;
      const saved = await api("openings", {
        name: "Pagination " + index,
        color: "white",
        route: { fen, moves: [index < 6 ? "b1b2" : "b1c1"] },
        ...(pages ? { destination: { kind: "existing", repertoire_id: pages } } : {}),
      });
      pages ??= saved.id;
    }

    // Remount so the ordinary picker loads the newly authored repertoire.
    await page.reload();
    await mountReview();
    await page.getByLabel("Repertoire", { exact: true }).selectOption(pages + "/white");
    await page.getByRole("button", { name: "Scan repertoire" }).click();
    await page.getByRole("button", { name: "More position pairs" }).waitFor();
    assert.equal(await pairList.locator("tbody tr").count(), 24);
    let entered;
    let release;
    const engineEntered = new Promise(resolve => { entered = resolve; });
    const engineHeld = new Promise(resolve => { release = resolve; });
    try {
      await page.route("**/api/openings/consistency/engine", async route => {
        entered();
        await engineHeld;
        await route.abort("failed").catch(() => {});
      }, { times: 1 });
      await page.getByRole("button", { name: "Check 8 pairs with Stockfish" }).click();
      await engineEntered;
      const secondPage = page.waitForResponse(response => response.url().endsWith("/consistency/scan")
        && Boolean(response.request().postDataJSON().after));
      await page.getByRole("button", { name: "More position pairs" }).click();
      const next = await (await secondPage).json();
      assert.equal(next.pairs.length, 12);
      assert.equal(next.next, null);
      await page.getByRole("button", { name: "More position pairs" }).waitFor({ state: "hidden" });
    } finally {
      release();
    }
    console.log("Openings consistency: mounted structural scan, native Stockfish, engine-independent preview, exact interrupted-save replay");
  } finally {
    const cleanup = await Promise.allSettled([
      browser?.close(), stopFixture(worker, { requireAcknowledgement: false }), stopFixture(service),
    ]);
    await rm(directory, { recursive: true, force: true });
    const failures = cleanup.filter(item => item.status === "rejected").map(item => item.reason);
    if (failures.length) throw new AggregateError(failures, "Fixture cleanup failed");
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
