// Usage: node tools/qualify_pack_advance.cjs TEMPO LICHESS_CATALOG
const { chromium, devices, webkit } = require("playwright-core");
const assert = require("node:assert/strict");
const { execFileSync, spawn } = require("node:child_process");
const { once } = require("node:events");
const { copyFileSync, mkdtempSync, rmSync } = require("node:fs");
const { createServer } = require("node:net");
const { tmpdir } = require("node:os");
const { join, resolve } = require("node:path");

const [binary, catalog] = process.argv.slice(2).map(input => resolve(input));
const pause = (ms) => new Promise(resolve => setTimeout(resolve, ms));
const sql = (db, statement, ...options) => execFileSync("sqlite3", [...options, db, statement], { encoding: "utf8" }).trim();
const quote = (value) => "'" + value.replaceAll("'", "''") + "'";
const indexPath = "**/api/tactics/packs";
const startPath = "**/api/tactics/plays";
const movePath = "**/api/tactics/plays/move";
const bands = Array.from({ length: 52 }, (_, index) => 1000 + index * 100);
const keysAt = (band) => Array.from({ length: 20 }, (_, index) =>
  "q" + ((band - 1000) / 100 * 20 + index).toString().padStart(4, "0"));
const button = (page, name) => page.getByRole("button", { name, exact: true });

async function unusedPort() {
  const server = createServer().listen(0, "127.0.0.1");
  await once(server, "listening");
  const { port } = server.address();
  await new Promise(resolve => server.close(resolve));
  return port;
}

function fixture(path) {
  const [puzzle] = JSON.parse(sql(catalog,
    "SELECT source_fen,source_moves,solver_fen FROM puzzles WHERE puzzle_id='03N75'", "-readonly", "-json"));
  const values = [puzzle.source_fen, puzzle.source_moves, puzzle.solver_fen].map(quote).join(",");
  sql(path, `
    CREATE TABLE metadata(key,value);
    CREATE TABLE packs(theme,rating_min,rating_end);
    CREATE TABLE pack_puzzles(theme,rating_min,position,puzzle_id);
    CREATE TABLE puzzles(puzzle_id,rating,source_fen,source_moves,solver_fen,tags);
    INSERT INTO metadata VALUES ('format','1'),('source_sha256','${"0".repeat(64)}');
    ${bands.map(band => `
      INSERT INTO packs VALUES ('mix',${band},${band + 100});
      ${keysAt(band).map((key, i) => `
        INSERT INTO puzzles VALUES ('${key}',${band},${values},'');
        INSERT INTO pack_puzzles VALUES ('mix',${band},${i + 1},'${key}');
      `).join("\n")}
    `).join("\n")}
  `);
}

async function clickSquare(page, color, square, touch) {
  const element = page.locator("cg-board");
  await element.scrollIntoViewIfNeeded();
  const board = await element.boundingBox();
  const file = square.charCodeAt(0) - 97;
  const rank = Number(square[1]) - 1;
  const x = board.x + (0.5 + (color === "white" ? file : 7 - file)) * board.width / 8;
  const y = board.y + (0.5 + (color === "white" ? 7 - rank : rank)) * board.height / 8;
  if (touch) await page.touchscreen.tap(x, y);
  else await page.mouse.click(x, y);
}

async function solve(page, play, touch, press) {
  await page.locator("button:enabled").filter({ hasText: /^Reveal answer$/ }).waitFor();
  const intermediate = page.waitForResponse(movePath);
  await clickSquare(page, play.color, "d6", touch);
  await clickSquare(page, play.color, "b8", touch);
  assert.equal((await (await intermediate).json()).result, null);
  await page.waitForFunction(() =>
    [...document.querySelectorAll("button")].some(button => button.textContent === "Reveal answer" && !button.disabled));
  const terminal = page.waitForResponse(movePath);
  await clickSquare(page, play.color, "a7", touch);
  await clickSquare(page, play.color, "b8", touch);
  await press(button(page, "Queen"));
  assert.equal((await (await terminal).json()).result.rating, "Good");
}

async function exercise(browserType, options, db, pack, band, refreshedPack) {
  const keys = keysAt(band);
  execFileSync(binary, ["import-lichess-packs", db, pack]);
  const port = await unusedPort();
  const origin = "http://127.0.0.1:" + port;
  let server;
  let browser;
  async function api(endpoint, body) {
    const response = await fetch(origin + "/api/" + endpoint, body === undefined ? {} : {
      method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
    });
    if (!response.ok) throw new Error(await response.text());
    return response.json();
  }
  async function startServer() {
    server = spawn(binary, ["serve", db, String(port), "--no-worker"], { stdio: "ignore" });
    for (let tries = 0; ; tries++) {
      if (await api("health").then(() => true).catch(() => false)) return;
      if (tries === 200) throw new Error("Fixture server did not start");
      await pause(20);
    }
  }
  async function stopServer() {
    if (server?.exitCode === null && server.signalCode === null) {
      server.kill();
      await once(server, "exit");
    }
  }
  try {
    await startServer();
    const { dataset, revision } = await api("tactics/packs");
    for (const puzzle of keys.slice(2)) {
      const play = await api("tactics/plays", { dataset, revision, puzzle, request: crypto.randomUUID(), practice: false });
      await api("tactics/plays/move", { dataset, play: play.play, step: play.step, played: null });
    }

    const touch = options.hasTouch === true;
    const press = locator => touch ? locator.tap() : locator.click();
    browser = await browserType.launch();
    const page = await browser.newPage(options);
    await page.addInitScript(() => {
      const original = IDBObjectStore.prototype.delete;
      IDBObjectStore.prototype.delete = function(key) {
        if (key?.[0] === "tactics" && key[2] === "start") {
          const session = JSON.parse(sessionStorage.getItem("tempo.tactic-pack-session"));
          window.packPlayBeforeCleanup = session?.play;
        }
        return original.call(this, key);
      };
    });
    const starts = [];
    const moves = [];
    const packPages = [];
    const memberReads = [];
    page.on("request", request => {
      const url = new URL(request.url());
      if (request.method() === "POST" && url.pathname === "/api/tactics/plays") starts.push(request.postDataJSON());
      if (request.method() === "POST" && url.pathname === "/api/tactics/plays/move") moves.push(request.postDataJSON());
      if (url.pathname === `/api/tactics/packs/mix/${band}`) memberReads.push(url.pathname);
      if (url.pathname === "/api/tactics/packs/mix" && url.searchParams.has("after")) {
        packPages.push(Number(url.searchParams.get("after")));
      }
    });
    await page.goto(origin);
    await press(button(page, "Tactics"));
    await page.getByLabel("Theme").selectOption("mix");
    const deepBand = band === bands.at(-1);
    if (deepBand) await press(button(page, "More packs"));
    const packHeader = page.getByRole("button", { name: new RegExp(`^${band}–${band + 100}`) });
    await press(packHeader);
    const first = page.waitForResponse(startPath);
    await press(button(page, "Play next puzzle"));
    const firstPlay = await (await first).json();
    assert.equal(firstPlay.puzzle, keys[0]);
    if (refreshedPack) {
      // Resume a retained play from the explicit list while the selected pack
      // is still loading. The board must keep that candidate pack attached.
      const secondary = await browser.newPage(options);
      const releaseMembers = Promise.withResolvers();
      try {
        await secondary.goto(origin);
        await press(button(secondary, "Tactics"));
        await secondary.getByLabel("Theme").selectOption("mix");
        await secondary.route(`**/api/tactics/packs/mix/${band}`, async route => {
          await releaseMembers.promise;
          await route.continue().catch(() => {});
        }, { times: 1 });
        await press(secondary.getByRole("button", { name: new RegExp(`^${band}–${band + 100}`) }));
        await press(secondary.getByText("In progress", { exact: true }));
        await press(button(secondary, `Resume ${firstPlay.puzzle}`));
        await button(secondary, "Back to pack").waitFor();
        await button(secondary, "Reveal answer").waitFor();
      } finally {
        releaseMembers.resolve();
        await secondary.close();
      }
      await page.route(indexPath, route =>
        route.fulfill({ status: 503, json: { error: "First pack index unavailable" } }), { times: 2 });
      const restored = page.waitForResponse(`**/api/tactics/plays/${firstPlay.play}`);
      await page.reload();
      await press(button(page, "Tactics"));
      assert.deepEqual(await (await restored).json(), firstPlay);
      await page.getByRole("alert").filter({ hasText: "First pack index unavailable" }).waitFor();
    }
    await solve(page, firstPlay, touch, press);

    assert.equal(await button(page, "Show solution").count(), 0);
    assert.equal(await button(page, "Back to result").count(), 0);
    assert.equal(await page.getByText(/^Repeat after \d+ cards$/).count(), 0);
    await press(page.locator(".header-actions").getByRole("button", { name: "Capture" }));
    await pause(1000);
    assert.equal(starts.length, 1);
    // Commit the automatic Start but lose the response, then reload.
    const accepted = Promise.withResolvers();
    const loseResponse = Promise.withResolvers();
    await page.route(startPath, async route => {
      const reply = await route.fetch();
      assert.equal(reply.status(), 200);
      accepted.resolve(await reply.json());
      await loseResponse.promise;
      await route.abort();
    }, { times: 1 });
    await press(page.getByRole("dialog").getByRole("button", { name: "Close" }));
    if (refreshedPack) {
      assert.equal(moves.length, 2);
      await page.route(`**/api/tactics/packs/mix/${band}`, route =>
        route.fulfill({ status: 503, json: { error: "Pack members unavailable" } }), { times: 1 });
      await press(button(page, "Retry"));
      await page.getByRole("alert").filter({ hasText: "Pack members unavailable" }).waitFor();
      await page.getByRole("status").filter({ hasText: "Good" }).waitFor();
      assert.equal(starts.length, 1);
      assert.equal(moves.length, 2);
      await press(button(page, "Retry"));
    }
    const second = await accepted.promise;
    assert.equal(moves.length, 2);
    try {
      assert.equal(await button(page, "Reveal answer").count(), 0);
      assert.equal(await page.getByRole("status").filter({ hasText: "Good" }).count(), 1);
      assert.equal(moves.length, 2, "Starting the next puzzle must not submit another move");
    } finally {
      loseResponse.resolve();
    }
    await button(page, "Retry").waitFor();
    assert.equal(second.puzzle, keys[1]);
    assert.equal(starts.length, 2);
    const allowIndex = Promise.withResolvers();
    await page.route(indexPath, async route => {
      await allowIndex.promise;
      await route.continue();
    }, { times: 1 });
    const allowMembers = Promise.withResolvers();
    await page.route(`**/api/tactics/packs/mix/${band}`, async route => {
      await allowMembers.promise;
      await route.continue();
    }, { times: 1 });
    const retried = page.waitForResponse(startPath);
    await page.reload();
    await press(button(page, "Tactics"));
    assert.deepEqual(await (await retried).json(), second);
    assert.deepEqual(starts[1], starts[2]);
    await page.waitForFunction(play => window.packPlayBeforeCleanup === play, second.play);
    try {
      await solve(page, second, touch, press);
      await page.getByRole("status").filter({ hasText: "Good" }).waitFor();
      assert.equal(starts.length, 3);
    } finally {
      allowIndex.resolve();
      allowMembers.resolve();
    }

    await packHeader.filter({ hasText: "20/20" }).waitFor();
    assert.equal(await packHeader.getAttribute("aria-expanded"), "true");
    await page.waitForFunction(band => document.activeElement?.textContent.startsWith(`${band}–`), band);
    assert.equal(starts.length, 3);
    assert.equal(sql(db, "SELECT count(*) FROM lichess_starts", "-readonly"), "20");
    assert.equal(sql(db, "SELECT count(*) FROM lichess_plays WHERE mode='first' AND result IS NOT NULL", "-readonly"), "20");

    const practice = page.waitForResponse(startPath);
    await press(page.getByRole("button", { name: /^Puzzle 1 .*Practice$/ }));
    const practicePlay = await (await practice).json();
    assert.equal(practicePlay.mode, "practice");
    await solve(page, practicePlay, touch, press);
    await packHeader.filter({ hasText: "20/20" }).waitFor();
    assert.equal(await packHeader.getAttribute("aria-expanded"), "true");
    assert.equal(starts.length, 4);
    if (deepBand) {
      const intervening = page.getByRole("button", { name: /^6000–6100/ });
      assert.equal(await intervening.count(), 0);
      assert.deepEqual(packPages, [5900, band - 1, band - 1]);
      await press(button(page, "More packs"));
      await intervening.waitFor();
      assert.equal(await packHeader.count(), 1);
      assert.deepEqual(packPages, [5900, band - 1, band - 1, 5900]);
    } else {
      assert.deepEqual(packPages, []);
    }

    if (refreshedPack) {
      // The catalog can change while a practice Start already pinned a play.
      const pinned = Promise.withResolvers();
      await page.route(startPath, async route => {
        const reply = await route.fetch();
        assert.equal(reply.status(), 200);
        pinned.resolve(await reply.json());
        await route.abort();
      }, { times: 1 });
      await press(page.getByRole("button", { name: /^Puzzle 1 .*Practice$/ }));
      const pinnedPlay = await pinned.promise;
      await button(page, "Retry").waitFor();
      const exactStart = starts.at(-1);
      await stopServer();
      execFileSync(binary, ["import-lichess-packs", db, refreshedPack]);
      await startServer();
      const updated = await api("tactics/packs");
      assert.equal(updated.dataset, dataset);
      assert.notEqual(updated.revision, revision);

      const selectedReads = memberReads.length;
      const restoredStart = page.waitForResponse(startPath);
      await page.reload();
      await press(button(page, "Tactics"));
      assert.deepEqual(await (await restoredStart).json(), pinnedPlay);
      assert.deepEqual(starts.at(-1), exactStart);
      await page.locator("button:enabled").filter({ hasText: /^Reveal answer$/ }).waitFor();
      await button(page, "Back to packs").waitFor();
      assert.equal(memberReads.length, selectedReads);

      const countAfterReplay = starts.length;
      const failIndex = Promise.withResolvers();
      await page.route(indexPath, async route => {
        await failIndex.promise;
        await route.fulfill({ status: 503, json: { error: "Pack index unavailable" } });
      }, { times: 1 });
      const restoredPlay = page.waitForResponse(`**/api/tactics/plays/${pinnedPlay.play}`);
      await page.reload();
      await press(button(page, "Tactics"));
      assert.deepEqual(await (await restoredPlay).json(), pinnedPlay);
      try {
        await page.locator("button:enabled").filter({ hasText: /^Reveal answer$/ }).waitFor();
      } finally {
        failIndex.resolve();
      }
      await solve(page, pinnedPlay, touch, press);
      await page.getByRole("alert").filter({ hasText: "Pack index unavailable" }).waitFor();
      assert.equal(starts.length, countAfterReplay);
      assert.equal(memberReads.length, selectedReads);
      await press(button(page, "Retry"));
      await page.getByLabel("Theme").waitFor();
      assert.equal(starts.length, countAfterReplay);
      assert.equal(memberReads.length, selectedReads);

      // A valid reply for the same numeric ID in another dataset is stale.
      await page.evaluate(play => sessionStorage.setItem("tempo.tactic-pack-session", JSON.stringify({
        dataset: play.dataset, play: play.play,
      })), pinnedPlay);
      await page.route(`**/api/tactics/plays/${pinnedPlay.play}`, route =>
        route.fulfill({ json: { ...pinnedPlay, dataset: "different-dataset" } }), { times: 1 });
      await page.reload();
      await press(button(page, "Tactics"));
      await page.getByLabel("Theme").waitFor();
      assert.equal(await button(page, "Reveal answer").count(), 0);
      assert.equal(await page.evaluate(() => sessionStorage.getItem("tempo.tactic-pack-session")), null);
      assert.equal(starts.length, countAfterReplay);
    }
  } finally {
    await browser?.close();
    await stopServer();
  }
}

(async () => {
  const root = mkdtempSync(join(tmpdir(), "tempo-pack-advance-"));
  try {
    const pack = join(root, "pack.db");
    fixture(pack);
    const updated = join(root, "updated-pack.db");
    copyFileSync(pack, updated);
    sql(updated, `UPDATE metadata SET value='${"1".repeat(64)}' WHERE key='source_sha256'`);
    await exercise(chromium, {}, join(root, "chromium.db"), pack, bands[0], updated);
    await exercise(webkit, devices["iPhone 13"], join(root, "webkit.db"), pack, bands.at(-1));
    console.log("Chromium and mobile WebKit passed pack continuation, shared feedback and Capture holds, exact Start recovery across a catalog update, independent catalog reads, pack completion, practice return and deep-band pagination.");
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
})().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
