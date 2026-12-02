// Usage is documented in README.md. All server writes use disposable databases.
const { chromium } = require("playwright-core");
const assert = require("node:assert/strict");
const { spawn, execFileSync } = require("node:child_process");
const { once } = require("node:events");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const net = require("node:net");

const [mode, ...args] = process.argv.slice(2);
const cases = {
  "apply-toast": applyReplyAcrossViews,
  "addressed-picker": boundedPickerAndOptionalReview,
  "page-independence": pageIndependence,
  "page-coalescing": pageCoalescing,
  "page-freshness": pageFreshness,
  "later-gap": laterGapAcrossTabs,
  "conflict-tables": browserFlow,
};
let selectedCase;
if (mode === "--candidate-only" && args.length === 3 && args[1] === "--case") {
  selectedCase = args[2];
  if (!Object.hasOwn(cases, selectedCase)) throw new Error("Unknown --case " + selectedCase);
  args.length = 1;
}
if (!["--candidate-only", "--predecessor-only"].includes(mode)
    || args.length !== (mode === "--candidate-only" ? 1 : 3)) {
  throw new Error("Use --candidate-only CANDIDATE [--case NAME] or --predecessor-only CANDIDATE PREDECESSOR SNAPSHOT");
}
const [candidate, predecessor, retainedDatabase] = args.map(value => path.resolve(value));
const chrome = process.env.TEMPO_QUALIFY_CHROME;
const stockfish = process.env.TEMPO_QUALIFY_STOCKFISH;
if (mode === "--candidate-only" && !selectedCase && stockfish) {
  const worker = path.join(path.dirname(candidate), "tempo-tactic-worker");
  try {
    fs.accessSync(stockfish, fs.constants.X_OK);
    fs.accessSync(worker, fs.constants.X_OK);
  } catch (error) {
    throw new Error("Native gap review requires executable Stockfish and a tempo-tactic-worker beside Tempo. See README.md.", { cause: error });
  }
}
const folder = fs.mkdtempSync(path.join(os.tmpdir(), "tgr-"));
const journal = "tempo-lean-gap-draft-v1";
const start = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
const anchor = "r1bqkbnr/pppppppp/2n5/8/8/5N2/PPPPPPPP/RNBQKB1R w KQkq - 2 2";
const originalPgn = "1. Nf3 Nc6 2. e4 e5 3. Nc3 Nf6 4. d4 exd4 5. Nxd4 *";
const twoConflicts = originalPgn.replace("2. e4 e5", "2. e4 e5 (2... e6 3. d4)");

function sql(db, command) {
  return execFileSync("sqlite3", [db, command], { encoding: "utf8" }).trim();
}

const quoted = value => "'" + String(value).replaceAll("'", "''") + "'";
function seedReport(db, id, repertoire, fen, moves, route = { fen: start, moves: [] }) {
  const scan = JSON.stringify({ repertoire, color: "white", route, through: 6 });
  const gaps = JSON.stringify([{ fen, moves, probability: 1 }]);
  const header = JSON.stringify({ model: "Maia-3", model_superseded: false, authored: 0, ended: 0, conflict: 0, unresolved: 0, total: 1 });
  const modelId = "maia3-5m-1500-history-v1";
  const hasModel = sql(db, "SELECT count(*) FROM pragma_table_info('coverage_view') WHERE name='model_id'") === "1";
  const report = JSON.stringify({ model: modelId, gaps: JSON.parse(gaps), reach: {}, paths: [], ended: 0, conflict: 0, unresolved: 0 });
  const projectedModel = hasModel ? "," + quoted(JSON.stringify(modelId)) : "";
  const hasRankInput = sql(db, "SELECT count(*) FROM sqlite_schema WHERE name='coverage_rank_input'") === "1";
  execFileSync("sqlite3", ["-batch", "-cmd", ".timeout 1000", db, `BEGIN IMMEDIATE;
    INSERT INTO coverage_report
      VALUES (${quoted(id)},${quoted(repertoire)}, (SELECT revision FROM coverage_revision WHERE repertoire=${quoted(repertoire)}),${quoted(scan)},${quoted(report)});
    INSERT INTO coverage_view VALUES (${quoted(id)},${quoted(header)},'{"cards":[],"paths":[]}'${projectedModel});
    INSERT INTO coverage_gap_page VALUES (${quoted(id)},0,${quoted(gaps)});
    ${hasRankInput ? `INSERT INTO coverage_rank_input VALUES (${quoted(id)},'{}',0);` : ""}
    COMMIT;`], { encoding: "utf8" });
}

async function withServer(binary, db, operation, env = process.env) {
  const socket = net.createServer();
  socket.listen(0, "127.0.0.1");
  await once(socket, "listening");
  const port = socket.address().port;
  await new Promise(resolve => socket.close(resolve));
  const origin = "http://127.0.0.1:" + port;
  const server = spawn(binary, ["serve", db, String(port), "--no-worker"], { stdio: ["ignore", "ignore", "inherit"], env });
  const api = async (endpoint, body, expected = 200) => {
    const response = await fetch(origin + "/api/" + endpoint, body === undefined ? {} : {
      method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
    });
    const data = await response.json();
    assert.equal(response.status, expected, JSON.stringify(data));
    return data;
  };
  try {
    for (let tries = 0; ; tries++) {
      if (await api("health").then(() => true, () => false)) break;
      if (tries === 149) throw new Error("Fixture server did not start");
      await new Promise(resolve => setTimeout(resolve, 20));
    }
    return await operation(origin, api);
  } finally {
    if (server.exitCode === null && server.signalCode === null) {
      const closed = once(server, "exit");
      server.kill();
      await closed;
    }
  }
}

async function openGaps(page, origin) {
  await page.goto(origin);
  await page.getByRole("button", { name: "Openings", exact: true }).click();
  await page.getByRole("button", { name: "Gaps", exact: true }).click();
  await page.getByRole("textbox", { name: "Paste PGN from Lichess" }).waitFor();
}

async function addOpening(api, name, moves, repertoire) {
  return (await api("openings", {
    name, color: "white", route: { fen: start, moves },
    ...(repertoire ? { destination: { kind: "existing", repertoire_id: repertoire } } : {}),
  })).id;
}

async function browserFlow(browser) {
  const db = path.join(folder, "browser.sqlite3");
  await withServer(candidate, db, async (origin, api) => {
    const line = ["e2e4", "e7e5", "g1f3", "b8c6", "b1c3", "g8f6", "f1b5"];
    const repertoire = await addOpening(api, "Main reply", [...line, "a7a6", "b5c6"]);
    await addOpening(api, "Keep legal tail", [...line, "h7h6", "a2a3"], repertoire);
    await addOpening(api, "Other conflict", ["e2e4", "e7e6", "g1f3", "b8c6", "b1c3"], repertoire);
    seedReport(db, "browser", repertoire, anchor, ["g1f3", "b8c6"]);
    const draft = { report: "browser", gap: 0, pgn: originalPgn };
    const conflict = (await api("coverage/preview", draft)).conflicts[0];
    sql(db, `WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<2000)
      INSERT INTO openings(id,repertoire_id,name,color,route,start_at)
      SELECT printf('!fixture-%04d',i),${quoted(repertoire)},'Other line','white',
      ${quoted(JSON.stringify({ fen: start, moves: ["e2e4"] }))},0 FROM n;`);
    const limited = await api("coverage/preview", draft);
    assert.equal(limited.conflicts[0].saved.line, conflict.saved.line);
    assert.equal(limited.conflicts[0].transposition, true);
    assert.equal(limited.conflicts[0].saved_route_recorded, true);
    assert.equal(limited.conflicts[0].saved_route_limited, true);
    const unavailable = await api("coverage/preview", {
      ...draft, replacements: { [conflict.position]: "d2d4" },
    }, 422);
    assert.equal(unavailable.code, "replacement_preview_unavailable");
    assert.equal(unavailable.reason, "work_limit");
    sql(db, "DELETE FROM openings WHERE id GLOB '!fixture-*';");

    const page = await browser.newPage({ viewport: { width: 820, height: 800 } });
    await page.addInitScript(({ key, pgn }) => {
      if (!localStorage.getItem(key)) localStorage.setItem(key, JSON.stringify({ report: "browser", index: 0, pgn }));
    }, { key: journal, pgn: twoConflicts });
    await openGaps(page, origin);

    const editor = page.getByRole("textbox", { name: "Paste PGN from Lichess" });
    const preview = page.getByRole("button", { name: "Preview", exact: true });
    const save = page.getByRole("button", { name: "Save to repertoire", exact: true });
    await preview.click();
    const conflicts = page.getByRole("table", { name: "Repertoire conflicts" });
    await conflicts.getByText("Same position by transposition").first().waitFor();
    assert.equal(await conflicts.locator("tbody tr").count(), 2);
    await conflicts.getByRole("button", { name: "Position", exact: true }).click();
    await conflicts.getByRole("button", { name: "Position", exact: true }).click();
    assert.match(await conflicts.locator("tbody tr").first().innerText(), /move 4/);
    assert.equal(await save.isDisabled(), true);
    const recommended = page.getByRole("button", { name: /Use repertoire reply.*Bb5.*Recommended/ });
    assert.equal(await recommended.evaluate(button => getComputedStyle(button).backgroundColor), "rgb(33, 77, 54)");
    await recommended.focus();
    await page.keyboard.press("Enter");
    await page.getByRole("table", { name: "Branches losing later moves" }).waitFor();
    assert.equal(await editor.inputValue(), twoConflicts);
    await page.getByRole("button", { name: "Keep editing" }).click();
    assert.equal(await editor.inputValue(), twoConflicts);
    await recommended.click();
    await page.getByRole("button", { name: "Keep legal moves" }).click();
    await page.getByText("1 new reply · 1 conflict", { exact: true }).waitFor();
    assert.match(await editor.inputValue(), /4\. Bb5/);
    assert.equal(await save.isDisabled(), true);
    await editor.fill(originalPgn.replace("4. d4 exd4 5. Nxd4", "4. Bb5"));
    await preview.click();
    await page.getByText("1 new reply · No remaining conflicts", { exact: true }).waitFor();
    assert.equal(await save.isEnabled(), true);

    await editor.fill(originalPgn);
    assert.equal(await save.isDisabled(), true);
    await preview.click();
    let release;
    let received;
    const held = new Promise(resolve => { release = resolve; });
    const responseHeld = new Promise(resolve => { received = resolve; });
    await page.route("**/api/coverage/correct", async route => {
      const response = await route.fetch();
      received();
      await held;
      await route.fulfill({ response });
    }, { times: 1 });
    await page.getByRole("button", { name: /Use new reply in both/ }).click();
    await responseHeld;
    await page.getByRole("button", { name: "Games", exact: true }).click();
    const delivered = page.waitForResponse("**/api/coverage/correct");
    release();
    await delivered;
    await page.getByRole("button", { name: "Openings", exact: true }).click();
    assert.equal(await editor.inputValue(), originalPgn);
    assert.equal(await page.getByText("Staged repertoire changes", { exact: true }).count(), 0);
    await preview.click();
    await page.getByRole("button", { name: /Use new reply in both/ }).click();
    await page.getByRole("heading", { name: "Affected saved lines" }).waitFor();
    await page.getByRole("table", { name: "Staged changes" }).getByRole("button", { name: "Remove change" }).waitFor();
    const details = page.getByRole("table", { name: "Affected saved lines" });
    assert.match(await details.innerText(), /5\. Bxc6 becomes illegal/);
    assert.match(await details.innerText(), /5\. a3/);
    const confirm = page.getByRole("button", { name: "Confirm repertoire changes and save" });
    assert.equal(await confirm.count(), 0);
    await page.getByRole("button", { name: "Review repertoire changes" }).click();
    assert.equal(await confirm.isEnabled(), true);
    await editor.fill(originalPgn + " ");
    assert.equal(await confirm.count(), 0);
    await preview.click();
    await page.getByRole("button", { name: "Review repertoire changes" }).click();

    let request;
    await page.route("**/api/coverage/replace", async route => {
      request = route.request().postDataJSON();
      assert.ok((await route.fetch()).ok());
      await route.abort();
    }, { times: 1 });
    await page.route("**/api/coverage", route => route.abort());
    await confirm.click();
    await page.getByRole("alert").waitFor();
    assert.ok(request);
    await page.reload();
    await openGaps(page, origin);
    let replayed;
    let deliverReplay;
    const holdReplay = new Promise(resolve => { deliverReplay = resolve; });
    const replayReady = new Promise(resolve => { replayed = resolve; });
    await page.route("**/api/coverage/replace", async route => {
      const response = await route.fetch();
      replayed({ request: route.request().postDataJSON(), accepted: response.ok() });
      await holdReplay;
      await route.fulfill({ response });
    }, { times: 1 });
    await page.getByRole("button", { name: "Retry same save" }).click();
    try {
      assert.deepEqual(await replayReady, { request, accepted: true });
      await page.getByRole("button", { name: "Games", exact: true }).click();
      await page.getByRole("button", { name: "Openings", exact: true }).click();
      await page.getByRole("button", { name: "Retry same save" }).waitFor();
      deliverReplay();
      await page.getByText("Repertoire changes and continuation saved.", { exact: true }).waitFor();
      assert.equal(await page.getByRole("button", { name: "Retry same save" }).count(), 0);
    } finally {
      deliverReplay();
    }
    assert.equal(sql(db, "SELECT count(*) FROM gap_save_receipt;"), "1");
    assert.equal(sql(db, "SELECT count(*) FROM openings WHERE archived=1;"), "2");
    await page.close();
  });
}

async function saveReplyAcrossViews(browser, remount) {
  const db = path.join(folder, remount ? "save-remount.sqlite3" : "save-peer.sqlite3");
  await withServer(candidate, db, async (origin, api) => {
    const repertoire = await addOpening(api, "Save remount", ["e2e4", "e7e5", "g1f3"]);
    seedReport(db, "saved-report", repertoire, anchor, ["g1f3", "b8c6"]);
    const context = await browser.newContext();
    const page = await context.newPage();
    await context.addInitScript(key => {
      if (!localStorage.getItem(key)) localStorage.setItem(key, JSON.stringify({
        report: "saved-report", index: 0, pgn: "1. Nf3 Nc6 2. d4 *"
      }));
    }, journal);
    let saves = 0;
    let original;
    let scans = 0;
    let committed;
    let deliver;
    const heldReply = new Promise(resolve => { deliver = resolve; });
    const saved = new Promise(resolve => { committed = resolve; });
    await page.route("**/api/coverage/save", async route => {
      saves++;
      const request = route.request().postDataJSON();
      if (saves === 1) {
        original = request;
        await route.fulfill({ json: { command: request.command, lines: [null] } });
        return;
      }
      assert.deepEqual(request, original);
      const response = await route.fetch();
      committed(response.ok());
      await heldReply;
      await route.fulfill({ response });
    });
    await page.route("**/api/coverage", async route => {
      scans++;
      await route.abort();
    });
    let releasePreview;
    try {
      await openGaps(page, origin);
      let observer;
      if (remount) {
        observer = await context.newPage();
        await openGaps(observer, origin);
        let previewStarted;
        const previewReady = new Promise(resolve => { previewStarted = resolve; });
        const heldPreview = new Promise(resolve => { releasePreview = resolve; });
        await observer.route("**/api/coverage/preview", async route => {
          previewStarted();
          await heldPreview;
          await route.abort();
        });
        await observer.getByRole("button", { name: "Preview", exact: true }).click();
        await previewReady;
      }
      await page.getByRole("button", {name:"Preview", exact:true}).click();
      await page.getByRole("button", {name:"Save to repertoire", exact:true}).click();
      await page.getByRole("alert").waitFor();
      assert.equal(sql(db, "SELECT count(*) FROM gap_save_receipt"), "0");
      assert.deepEqual(await page.evaluate(key => JSON.parse(localStorage.getItem(key)), journal + ".save"), original);
      await page.getByRole("button", {name:"Retry same save"}).click();
      assert.equal(await saved, true);
      assert.equal(sql(db, "SELECT count(*) FROM gap_save_receipt"), "1");
      const retry = page.getByRole("button", {name:"Retry same save"});
      if (remount) {
        await page.getByRole("button", {name:"Games", exact:true}).click();
        await page.getByRole("button", {name:"Openings", exact:true}).click();
        await retry.waitFor();
        deliver();
      } else {
        const peer = await context.newPage();
        await openGaps(peer, origin);
        await peer.route("**/api/coverage", route => route.abort());
        await peer.getByRole("button", { name: "Retry same save" }).click();
        await peer.getByText("Continuation saved.", { exact: true }).waitFor();
      }
      await page.getByText("Continuation saved.", {exact:true}).waitFor({timeout:3000});
      assert.equal(await retry.count(), 0);
      assert.equal(await page.getByText("Working…", {exact:true}).count(), 0);
      if (observer) {
        await observer.getByText("Continuation saved.", { exact: true }).waitFor();
        assert.equal(await observer.getByRole("button", {name:"Retry scan", exact:true}).isEnabled(), true);
        const discarded = observer.waitForEvent("requestfailed", request => request.url().endsWith("/api/coverage/preview"));
        releasePreview();
        await discarded;
        await observer.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
        assert.equal(await observer.getByRole("alert").count(), 0);
      }
      assert.equal(scans, 0);
      await page.getByRole("button", {name:"Retry scan", exact:true}).click({timeout:3000});
      await page.getByRole("alert").waitFor();
      if (!remount) {
        const delivered = page.waitForResponse("**/api/coverage/save");
        deliver();
        await delivered;
        assert.equal(await page.getByText("Continuation saved.", {exact:true}).count(), 1);
        assert.equal(await page.getByRole("alert").count(), 1);
      }
      assert.equal(scans, 1);
      assert.equal(saves, 2);
      assert.equal(sql(db, "SELECT count(*) FROM gap_save_receipt"), "1");
    } finally {
      deliver();
      releasePreview?.();
      await context.close();
    }
  });
}

async function saveProgressAcrossVisibility(browser) {
  const db = path.join(folder, "save-observation.sqlite3");
  await withServer(candidate, db, async (origin, api) => {
    const repertoire = await addOpening(api, "Save observation", ["e2e4", "e7e5", "g1f3"]);
    seedReport(db, "observed-report", repertoire, anchor, ["g1f3", "b8c6"]);
    const page = await browser.newPage();
    const saveReply = Promise.withResolvers();
    const saveCommitted = Promise.withResolvers();
    const lateProgress = Promise.withResolvers();
    const progressPath = "/api/coverage/save/";
    const isProgress = request => new URL(request.url()).pathname.startsWith(progressPath);
    const active = new Set();
    let polls = 0;
    let peak = 0;
    let saves = 0;
    page.on("request", request => {
      if (!isProgress(request)) return;
      polls++;
      active.add(request);
      peak = Math.max(peak, active.size);
    });
    page.on("requestfailed", request => active.delete(request));
    page.on("requestfinished", request => active.delete(request));
    await page.addInitScript(key => {
      if (!localStorage.getItem(key)) localStorage.setItem(key, JSON.stringify({
        report: "observed-report", index: 0, pgn: "1. Nf3 Nc6 2. d4 *"
      }));
    }, journal);
    await page.route("**/api/coverage/save/*", async route => {
      await lateProgress.promise;
      // The client has already aborted these held requests.
      await route.fulfill({ json: { finished: 99, total: 99 } }).catch(() => {});
    });
    await page.route("**/api/coverage/save", async route => {
      saves++;
      const reply = await route.fetch();
      saveCommitted.resolve({ body: route.request().postDataJSON(), ok: reply.ok() });
      await saveReply.promise;
      await route.fulfill({ response: reply });
    });
    const hidden = value => page.evaluate(value => {
      Object.defineProperty(document, "hidden", { configurable: true, value });
      document.dispatchEvent(new Event("visibilitychange"));
    }, value);
    try {
      await openGaps(page, origin);
      await page.getByRole("button", { name: "Preview", exact: true }).click();
      await page.getByRole("button", { name: "Save to repertoire", exact: true }).click();
      const command = await saveCommitted.promise;
      assert.ok(command.ok);
      await waitFor(() => polls >= 2);
      assert.equal(peak, 1, "A stalled read must end before the next read starts");
      assert.equal(active.size, 1);

      const cancelledWhenHidden = page.waitForEvent("requestfailed", { predicate: isProgress });
      await hidden(true);
      await cancelledWhenHidden;
      await new Promise(resolve => setTimeout(resolve, 850));
      assert.equal(polls, 2);
      await hidden(false);
      await waitFor(() => polls === 3 && active.size === 1);

      const cancelledOnNavigation = page.waitForEvent("requestfailed", { predicate: isProgress });
      await page.getByRole("button", { name: "Games", exact: true }).click();
      await cancelledOnNavigation;
      await page.getByRole("button", { name: "Openings", exact: true }).click();
      await page.getByRole("button", { name: "Retry same save" }).waitFor();
      lateProgress.resolve();
      await new Promise(resolve => setTimeout(resolve, 850));
      assert.equal(polls, 3);
      assert.equal(saves, 1);
      assert.deepEqual(await page.evaluate(key => JSON.parse(localStorage.getItem(key)), journal + ".save"), command.body);
      assert.equal(await page.getByText(/99 of 99/).count(), 0);

      saveReply.resolve();
      await page.getByText("Continuation saved.", { exact: true }).waitFor();
      assert.equal(saves, 1);
      assert.equal(sql(db, "SELECT count(*) FROM gap_save_receipt"), "1");
    } finally {
      lateProgress.resolve();
      saveReply.resolve();
      await page.context().close();
    }
  });
}

async function applyReplyAcrossViews(browser) {
  const db = path.join(folder, "apply-remount.sqlite3");
  await withServer(candidate, db, async (origin, api) => {
    const repertoire = await addOpening(api, "Apply remount", ["e2e4", "e7e5", "g1f3"]);
    seedReport(db, "apply-report", repertoire, anchor, ["g1f3", "b8c6"]);
    const context = await browser.newContext();
    await context.addInitScript(key => {
      if (!localStorage.getItem(key)) localStorage.setItem(key, JSON.stringify({
        report: "apply-report", index: 0, pgn: "1. Nf3 Nc6 2. d4 *"
      }));
    }, journal);
    const page = await context.newPage();
    const second = await context.newPage();
    let deliver;
    let committed;
    const held = new Promise(resolve => { deliver = resolve; });
    const ready = new Promise(resolve => { committed = resolve; });
    await page.route("**/api/coverage/apply-report/apply", async route => {
      const response = await route.fetch();
      committed(response.ok());
      await held;
      await route.fulfill({ response });
    }, { times: 1 });
    try {
      await openGaps(page, origin);
      await page.getByRole("button", { name: "Apply to opening order" }).click();
      assert.equal(await ready, true);
      await page.getByRole("button", { name: "Games", exact: true }).click();
      await page.getByRole("button", { name: "Openings", exact: true }).click();
      await page.getByRole("button", { name: "Retry applying order" }).waitFor();
      await openGaps(second, origin);
      // The second tab resolves the exact replay, then starts a newer command.
      await second.getByRole("button", { name: "Retry applying order" }).click();
      const applied = tab => tab.locator(".ui-toast-message").filter({ hasText: /Applied opening order for 0 reached cards/ });
      await applied(second).waitFor();
      await applied(page).waitFor();
      await second.getByRole("button", { name: "Library", exact: true }).click();
      await applied(second).waitFor({ state: "detached", timeout: 1000 });
      await second.getByRole("button", { name: "Gaps", exact: true }).click();
      const editor = second.getByRole("textbox", { name: "Paste PGN from Lichess" });
      await editor.waitFor();
      assert.equal(await applied(second).count(), 0, "Remount must not replay a seen acknowledgement");
      await editor.fill("1. Nf3 Nc6 2. e4 *");
      let nextCommand;
      await second.route("**/api/coverage/apply-report/apply", async route => {
        nextCommand = route.request().postDataJSON();
        await route.fulfill({ json: { ...nextCommand, id: "apply-report" } });
      }, { times: 1 });
      await second.getByRole("button", { name: "Apply to opening order" }).click();
      await second.getByRole("alert").waitFor();
      const delivered = page.waitForResponse("**/api/coverage/apply-report/apply");
      deliver();
      await delivered;
      await page.getByRole("button", { name: "Retry applying order" }).waitFor();
      assert.equal(await applied(page).count(), 0, "The previous Apply confirmation must clear while the newer command is pending");
      assert.equal(await applied(second).count(), 0, "The authoring tab also clears its previous Apply confirmation");
      assert.equal(await editor.inputValue(), "1. Nf3 Nc6 2. e4 *");
      assert.deepEqual(await page.evaluate(key => JSON.parse(localStorage.getItem(key)), journal + ".apply"),
        { ...nextCommand, report: "apply-report" });
      assert.equal(sql(db, "SELECT count(*) FROM applied_forecast"), "1");
      await second.getByRole("button", { name: "Retry applying order" }).click();
      await applied(page).waitFor();
      await page.getByRole("button", { name: "Retry applying order" }).waitFor({ state: "hidden" });
      assert.equal(sql(db, "SELECT count(*) FROM applied_forecast"), "2");
    } finally {
      deliver();
      await context.close();
    }
  });
}

async function pageIndependence(browser) {
  const db = path.join(folder, "page-independence.sqlite3");
  await withServer(candidate, db, async (origin, api) => {
    const repertoire = await addOpening(api, "Page independence", ["e2e4", "e7e5", "g1f3"]);
    const report = "page-independence";
    seedReport(db, report, repertoire, anchor, ["g1f3", "b8c6"]);
    const gaps = Array.from({ length: 30 }, () => ({
      fen: anchor, moves: ["g1f3", "b8c6"], probability: 1,
    }));
    sql(db, `UPDATE coverage_view SET header=json_set(header,'$.total',31) WHERE report_id='${report}';
      UPDATE coverage_gap_page SET gaps=${quoted(JSON.stringify(gaps))} WHERE report_id='${report}';`);
    const page = await browser.newPage();
    try {
      await page.addInitScript(({ key, report }) => {
        localStorage.setItem(key, JSON.stringify({ report, index: 0, pgn: "1. Nf3 Nc6 2. d4 *" }));
      }, { key: journal, report });
      const pagePath = "**/api/coverage/" + report + "/gaps?offset=30";
      let allowPage;
      const held = new Promise(resolve => { allowPage = resolve; });
      let arrived;
      const started = new Promise(resolve => { arrived = resolve; });
      await page.route(pagePath, async route => {
        arrived();
        await held;
        await route.fulfill({ json: { id: report, gaps: [] } }).catch(() => {});
      });
      await openGaps(page, origin);
      const preview = page.getByRole("button", { name: "Preview", exact: true });
      const apply = page.getByRole("button", { name: "Apply to opening order for due reviews" });
      const editor = page.getByRole("textbox", { name: "Paste PGN from Lichess" });
      const more = page.getByRole("button", { name: "Show more gaps" });
      try {
        await more.click();
        await started;
        assert.equal(await more.isEnabled(), false, "A page read prevents duplicate append delivery");
        assert.equal(await preview.isEnabled(), true, "A held page read must leave Preview enabled");
        assert.equal(await apply.isEnabled(), true, "A held page read must leave Apply enabled");
        assert.equal(await editor.isEnabled(), true, "A held page read must leave the draft editable");
        const cancelled = page.waitForEvent("requestfailed", { predicate: request => request.url().endsWith("/gaps?offset=30") });
        await page.evaluate(() => {
          Object.defineProperty(document, "hidden", { configurable: true, value: true });
          document.dispatchEvent(new Event("visibilitychange"));
        });
        assert.match((await cancelled).failure().errorText, /ABORTED/);
      } finally {
        allowPage();
      }
    } finally {
      await page.close();
    }
  });
}

async function pageCoalescing(browser) {
  const db = path.join(folder, "page-coalescing.sqlite3");
  await withServer(candidate, db, async (origin, api) => {
    const repertoire = await addOpening(api, "Page coalescing", ["e2e4", "e7e5", "g1f3"]);
    const report = "page-coalescing";
    seedReport(db, report, repertoire, anchor, ["g1f3", "b8c6"]);
    const gaps = Array.from({ length: 30 }, () => ({
      fen: anchor, moves: ["g1f3", "b8c6"], probability: 1,
    }));
    const later = { ...gaps[0], probability: 0.43 };
    sql(db, `UPDATE coverage_view SET header=json_set(header,'$.total',31) WHERE report_id='${report}';
      UPDATE coverage_gap_page SET gaps=${quoted(JSON.stringify(gaps))} WHERE report_id='${report}';
      INSERT INTO coverage_gap_page VALUES ('${report}',1,${quoted(JSON.stringify([later]))});`);
    const page = await browser.newPage();
    let releasePage;
    const held = new Promise(resolve => { releasePage = resolve; });
    let pagePending;
    const pending = new Promise(resolve => { pagePending = resolve; });
    const pagePath = "/api/coverage/" + report + "/gaps?offset=30";
    try {
      await page.addInitScript(({ key, report, pagePath }) => {
        localStorage.setItem(key, JSON.stringify({ report, index: 30, pgn: "1. Nf3 Nc6 2. d4 *" }));
        const original = window.fetch;
        window.gapPageRequests = 0;
        window.fetch = (...args) => {
          if (args[0] === pagePath) window.gapPageRequests++;
          return original(...args);
        };
      }, { key: journal, report, pagePath });
      await page.route("**" + pagePath, async route => {
        const response = await route.fetch();
        pagePending();
        await held;
        await route.fulfill({ response }).catch(() => {});
      });
      await page.goto(origin);
      await page.getByRole("button", { name: "Openings", exact: true }).click();
      await page.getByRole("button", { name: "Gaps", exact: true }).click();
      await pending;
      await page.getByRole("button", { name: "Show more gaps" }).click();
      assert.equal(await page.evaluate(() => window.gapPageRequests), 1,
        "The retained gap and Show more share the same in-flight page");
      assert.equal(await page.getByRole("button", { name: "Apply to opening order for due reviews" }).isEnabled(), true);
      releasePage();
      await page.getByRole("textbox", { name: "Paste PGN from Lichess" }).waitFor();
      await page.getByRole("navigation", { name: "Forecast gaps pages" }).getByRole("button", { name: "Next", exact: true }).click();
      await page.getByRole("cell", { name: "43%", exact: true }).waitFor();
      assert.equal(await page.evaluate(() => window.gapPageRequests), 1);
    } finally {
      releasePage();
      await page.close();
    }
  });
}

async function pageFreshness(browser) {
  const db = path.join(folder, "page-freshness.sqlite3");
  await withServer(candidate, db, async (origin, api) => {
    const repertoire = await addOpening(api, "Page freshness", ["e2e4", "e7e5", "g1f3"]);
    const report = "page-freshness";
    seedReport(db, report, repertoire, anchor, ["g1f3", "b8c6"]);
    const gaps = Array.from({ length: 30 }, () => ({
      fen: anchor, moves: ["g1f3", "b8c6"], probability: 1,
    }));
    const later = { ...gaps[0], probability: 0.43 };
    sql(db, `UPDATE coverage_view SET header=json_set(header,'$.total',31) WHERE report_id='${report}';
      UPDATE coverage_gap_page SET gaps=${quoted(JSON.stringify(gaps))} WHERE report_id='${report}';
      INSERT INTO coverage_gap_page VALUES ('${report}',1,${quoted(JSON.stringify([later]))});`);

    const page = await browser.newPage();
    try {
      await page.addInitScript(({ key, report }) => {
        localStorage.setItem(key, JSON.stringify({ report, index: 0, pgn: "1. Nf3 Nc6 2. d4 *" }));
      }, { key: journal, report });
      await openGaps(page, origin);
      const apply = page.getByRole("button", { name: "Apply to opening order for due reviews" });
      assert.equal(await apply.isEnabled(), true);
      await addOpening(api, "Freshness revision", ["e2e4", "c7c5", "g1f3"], repertoire);
      const received = page.waitForResponse("**/api/coverage/" + report + "/gaps?offset=30");
      await page.getByRole("button", { name: "Show more gaps" }).click();
      assert.equal((await (await received).json()).stale, true);
      await page.getByRole("navigation", { name: "Forecast gaps pages" }).getByRole("button", { name: "Next", exact: true }).click();
      await page.getByRole("cell", { name: "43%", exact: true }).waitFor();
      assert.equal(await apply.isEnabled(), false, "A matching stale page disables Apply");
    } finally {
      await page.close();
    }

    const retained = await browser.newPage();
    let release;
    const held = new Promise(resolve => { release = resolve; });
    let entered;
    const pending = new Promise(resolve => { entered = resolve; });
    try {
      await retained.addInitScript(({ key, report }) => {
        localStorage.setItem(key, JSON.stringify({ report, index: 30, pgn: "1. Nf3 Nc6 2. d4 *" }));
      }, { key: journal, report });
      await retained.route("**/api/coverage/" + report + "/gaps?offset=30", async route => {
        const response = await route.fetch();
        entered();
        await held;
        await route.fulfill({ response }).catch(() => {});
      });
      await retained.route("**/api/coverage", route => route.fulfill({ json: { id: "new-unavailable" } }));
      await retained.route("**/api/coverage/new-unavailable/gaps", route =>
        route.fulfill({ status: 503, json: { error: "Replacement page unavailable" } }));
      await retained.goto(origin);
      await retained.getByRole("button", { name: "Openings", exact: true }).click();
      await retained.getByRole("button", { name: "Gaps", exact: true }).click();
      await pending;
      await retained.getByRole("button", { name: "Retry scan", exact: true }).click();
      await retained.getByRole("alert").filter({ hasText: "Replacement page unavailable" }).waitFor();
      release();
      const editor = retained.getByRole("textbox", { name: "Paste PGN from Lichess" });
      await editor.waitFor({ timeout: 3000 });
      assert.equal(await editor.inputValue(), "1. Nf3 Nc6 2. d4 *");
    } finally {
      release();
      await retained.close();
    }
  });
}

async function laterGapAcrossTabs(browser) {
  const db = path.join(folder, "later-gap.sqlite3");
  await withServer(candidate, db, async (origin, api) => {
    const repertoire = await addOpening(api, "Later page", ["e2e4", "e7e5", "g1f3"]);
    seedReport(db, "later-report", repertoire, anchor, ["g1f3", "b8c6"]);
    const first = Array.from({length: 30}, (_, index) => ({
      fen: anchor.replace(" 2 2", " " + (10 + index) + " 2"), moves: ["g1f3", "b8c6"], probability: 1,
    }));
    const later = [
      { fen: anchor, moves: ["g1f3", "b8c6"], probability: 0.43 },
      { fen: anchor.replace(" 2 2", " 3 2"), moves: ["e2e4", "e7e5"], probability: 0.42 },
    ];
    sql(db, `UPDATE coverage_view SET header=json_set(header,'$.total',32) WHERE report_id='later-report';
      UPDATE coverage_gap_page SET gaps=${quoted(JSON.stringify(first))} WHERE report_id='later-report';
      INSERT INTO coverage_gap_page VALUES ('later-report',1,${quoted(JSON.stringify(later))});`);
    const context = await browser.newContext();
    await context.addInitScript(key => {
      if (!localStorage.getItem(key)) localStorage.setItem(key, JSON.stringify({ report: "later-report", index: 0 }));
    }, journal);
    const observer = await context.newPage();
    const author = await context.newPage();
    try {
      await openGaps(observer, origin);
      await openGaps(author, origin);
      const pageLoaded = author.waitForResponse("**/api/coverage/later-report/gaps?offset=30");
      await author.getByRole("button", { name: "Show more gaps" }).click();
      await pageLoaded;
      const table = author.getByRole("table", { name: "Forecast gaps" });
      const pager = author.getByRole("navigation", { name: "Forecast gaps pages" });
      await pager.getByRole("button", { name: "Next", exact: true }).click();
      await table.getByRole("cell", { name: "42%", exact: true }).waitFor();
      await table.getByRole("button", { name: "Probability", exact: true }).click();
      assert.equal(await table.locator('tbody tr').count(), 20);
      let holdReview, reachedReview;
      const heldReview = new Promise(resolve => { holdReview = resolve; });
      const reviewRequested = new Promise(resolve => { reachedReview = resolve; });
      await author.route("**/api/coverage/gaps/review", async route => {
        const address = route.request().postDataJSON();
        if (address.gap !== 31) return route.continue();
        reachedReview();
        await heldReview;
        await route.fulfill({ json: { ...address, status: "covered", san: "Obsolete review" } }).catch(() => {});
      });
      await table.getByRole("row").filter({ has: author.getByRole("cell", { name: "42%", exact: true }) }).getByRole("button").click();
      await reviewRequested;
      await author.waitForFunction(() => {
        const heading = document.activeElement;
        return heading?.textContent === "Your white reply" && heading.getBoundingClientRect().top >= -1 &&
          heading.getBoundingClientRect().bottom <= innerHeight;
      });
      await observer.getByRole("link", { name: "Open line in Lichess" }).waitFor();
      await observer.waitForFunction(() => document.querySelector("a[href*='e4']"));
      await table.getByRole("row").filter({ has: author.getByRole("cell", { name: "43%", exact: true }) }).getByRole("button").click();
      holdReview();
      await author.getByRole("button", { name: "Retry review" }).waitFor();
      assert.equal(await author.getByText("Obsolete review", { exact: false }).count(), 0);
      await observer.waitForFunction(() => document.querySelector("a[href*='Nf3']"));
      const editor = author.getByRole("textbox", { name: "Paste PGN from Lichess" });
      await editor.fill("1. Nf3 Nc6 2. d4 *");
      await author.getByRole("button", { name: "Preview", exact: true }).click();
      let pending;
      await author.route("**/api/coverage/save", async route => {
        pending = route.request().postDataJSON();
        await route.abort();
      });
      await author.getByRole("button", { name: "Save to repertoire", exact: true }).click();
      await author.getByRole("alert").waitFor();
      assert.equal(pending.draft.gap, 30);
      await observer.route("**/api/coverage/save", async route => {
        assert.deepEqual(route.request().postDataJSON(), pending);
        await route.continue();
      });
      await observer.route("**/api/coverage", route => route.abort());
      await observer.getByRole("button", { name: "Retry same save" }).click();
      await observer.getByText("Continuation saved.", { exact: true }).waitFor();
      await author.getByText("Continuation saved.", { exact: true }).waitFor();
      assert.equal(await author.getByRole("alert").count(), 0);
      assert.equal(await author.getByText(/Saving continuation/).count(), 0);
      assert.equal(sql(db, "SELECT count(*) FROM gap_save_receipt"), "1");

      seedReport(db, "new-report", repertoire, anchor, ["g1f3", "b8c6"]);
      let releasePage;
      let fetchedPage;
      const holdPage = new Promise(resolve => { releasePage = resolve; });
      const pageFetched = new Promise(resolve => { fetchedPage = resolve; });
      await observer.route("**/api/coverage/later-report/gaps?offset=30", async route => {
        const response = await route.fetch();
        fetchedPage();
        await holdPage;
        await route.fulfill({ response }).catch(() => {});
      }, { times: 1 });
      try {
        const dropped = observer.waitForEvent("requestfailed", { predicate: request => request.url().endsWith("/later-report/gaps?offset=30") });
        await observer.getByRole("button", { name: "Show more gaps" }).click();
        await pageFetched;
        await author.route("**/api/coverage", route => route.fulfill({ json: { id: "new-report" } }));
        const loaded = observer.waitForResponse("**/api/coverage/new-report/gaps");
        await author.getByRole("button", { name: "Scan repertoire" }).click();
        await loaded;
        const apply = observer.getByRole("button", { name: "Apply to opening order" });
        await observer.getByRole("button", { name: "Show more gaps" }).waitFor({ state: "hidden" });
        assert.equal(await apply.isEnabled(), true);
        assert.match((await dropped).failure().errorText, /ABORTED/);
        releasePage();
        // Wait for the handler's continuation, including the run finalizer.
        await observer.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
        assert.equal(await apply.isEnabled(), true);
        assert.equal(await observer.getByRole("button", { name: "Show more gaps" }).count(), 0);
      } finally {
        releasePage();
      }
    } finally {
      await context.close();
    }
  });
}

async function cancelledScans(browser) {
  const db = path.join(folder, "cancellation.sqlite3");
  const model = path.join(folder, "Library/Application Support/Tempo Lean/Maia3");
  const launcher = path.join(model, "venv/bin/python");
  const marker = path.join(model, "pid");
  fs.mkdirSync(path.dirname(launcher), { recursive: true });
  fs.writeFileSync(launcher, '#!/bin/sh\necho $$ > "$3/pid"\nexec /bin/sleep 60\n', { mode: 0o700 });

  await withServer(candidate, db, async (origin, api) => {
    const repertoire = await addOpening(api, "Cancellation", ["e2e4", "e7e5", "g1f3"]);
    seedReport(db, "saved-report", repertoire, anchor, ["g1f3", "b8c6"]);
    const page = await browser.newPage();
    await page.addInitScript(key => {
      if (!localStorage.getItem(key)) localStorage.setItem(key, JSON.stringify({
        report: "saved-report", index: 0, pgn: "1. Nf3 Nc6 2. d4 *"
      }));
    }, journal);
    async function leaveDuringModel() {
      await waitFor(() => fs.existsSync(marker) && Number(fs.readFileSync(marker, "utf8")) > 0);
      const pid = Number(fs.readFileSync(marker, "utf8"));
      await page.getByRole("button", {name:"Games",exact:true}).click();
      await waitFor(() => {
        try { process.kill(pid, 0); return false; }
        catch (error) { if (error.code === "ESRCH") return true; throw error; }
      });
      fs.unlinkSync(marker);
    }
    await openGaps(page, origin);
    await page.getByRole("button", { name: "Scan repertoire" }).click();
    await leaveDuringModel();
    await openGaps(page, origin);
    await page.getByRole("button", { name: "Preview", exact:true }).click();
    await page.getByRole("button", { name: "Save to repertoire", exact:true }).click();
    const savedToast = page.locator(".ui-toast-message").filter({ hasText: /^Continuation saved\.$/ });
    await savedToast.waitFor();
    await leaveDuringModel();
    await openGaps(page, origin);
    await page.getByRole("button", { name: "Retry scan", exact: true }).waitFor();
    assert.equal(await savedToast.count(), 0, "A restored acknowledgement does not announce the old save");
    assert.equal(await page.getByRole("button", {name:"Retry same save"}).count(), 0);
    assert.equal(sql(db, "SELECT count(*) FROM gap_save_receipt"), "1");
    assert.equal(sql(db, "SELECT count(*) FROM coverage_report"), "1");
    await page.close();
  }, {...process.env, HOME:folder});
}

async function waitFor(predicate) {
  for (let attempt=0; attempt<250; attempt++) {
    if (predicate()) return;
    await new Promise(resolve => setTimeout(resolve, 20));
  }
  throw new Error("Timed out waiting for the disposable model process");
}

async function boundedPickerAndOptionalReview(browser) {
  const db = path.join(folder, "bounded-review.sqlite3");
  await withServer(candidate, db, async (origin, api) => {
    const repertoire = await addOpening(api, "Review target", ["e2e4", "e7e5", "g1f3"]);
    seedReport(db, "bounded-review", repertoire, anchor, ["g1f3", "b8c6"]);
    const held = "1. Nf3 Nc6 2. d4 *";
    for (const noise of [0, 120]) {
      if (noise) sql(db, `WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<${noise})
        INSERT INTO repertoire_choices(repertoire_id,color,example_line) SELECT printf('!qualify-%04d',i),'white',printf('Other %d',i) FROM n;`);
      const page = await browser.newPage();
      try {
        await page.addInitScript(({ key, repertoire, held }) => localStorage.setItem(key, JSON.stringify({
          book: repertoire + "/white", report: "bounded-review", index: 0, pgn: held,
        })), { key: journal, repertoire, held });
        await page.goto(origin);
        const openingList = page.waitForResponse(response =>
          new URL(response.url()).pathname === "/api/openings/repertoires");
        await page.getByRole("button", { name: "Openings", exact: true }).click();
        await openingList;
        const pickerRequests = [];
        page.on("request", request => {
          const url = new URL(request.url());
          if (url.pathname.startsWith("/api/openings/repertoires")) pickerRequests.push(url);
        });
        if (noise) {
          const selectionLookup = page.waitForRequest(request =>
            new URL(request.url()).pathname === `/api/openings/repertoires/${repertoire}/white`);
          await page.route("**/api/coverage/bounded-review/gaps", async route => {
            await selectionLookup;
            await route.continue();
          }, { times: 1 });
        }
        await page.getByRole("button", { name: "Gaps", exact: true }).click();
        const picker = page.getByRole("combobox", { name: "Repertoire" });
        await picker.locator(`option[value="${repertoire}/white"]`).waitFor({ state: "attached" });
        assert.equal(await picker.inputValue(), repertoire + "/white");
        await page.getByRole("heading", { name: "Review target · white", exact: true }).waitFor();
        assert.equal(pickerRequests.filter(url => url.pathname === "/api/openings/repertoires").length, 1);
        assert.equal(pickerRequests.filter(url =>
          url.pathname === `/api/openings/repertoires/${repertoire}/white`).length, noise ? 1 : 0);
        assert.equal(await picker.locator("option").count(), noise ? 51 : 1);
        if (noise) {
          const later = page.waitForResponse(response => new URL(response.url()).searchParams.has("after"));
          await page.getByRole("button", { name: "Load more repertoires" }).click();
          assert.equal(new URL((await later).url()).searchParams.get("after"), "!qualify-0050");
          assert.equal(await picker.inputValue(), repertoire + "/white");
        }

        const editor = page.getByRole("textbox", { name: "Paste PGN from Lichess" });
        await editor.waitFor();
        assert.equal(await editor.inputValue(), held);
        const errors = [];
        let incomplete = true;
        page.on("pageerror", error => errors.push(error.message));
        await page.route("**/api/coverage/gaps/review", route => {
          const address = route.request().postDataJSON();
          if (incomplete) return route.fulfill({ json: { ...address, status: "ranked" } });
          const move = { first_move: "e2e4", san: "d4", score: { kind: "centipawns", white: 20 } };
          return route.fulfill({ json: { ...address, status: "ranked",
            best: move, winning_mate: false, similarity_available: true,
            choices: [{ ...move, example: null, distance: null }],
          } });
        });
        await page.getByRole("button", { name: "Work on next gap" }).click();
        const retryReview = page.getByRole("button", { name: "Retry review" });
        await retryReview.waitFor();
        incomplete = false;
        const contradictory = page.waitForResponse("**/api/coverage/gaps/review");
        await retryReview.click();
        await contradictory;
        await retryReview.waitFor();
        assert.equal(await page.getByRole("button", { name: "Use reply" }).count(), 0);
        assert.equal(await editor.inputValue(), held);
        assert.equal(errors.length, 0);
        const preview = page.waitForResponse("**/api/coverage/preview");
        await page.getByRole("button", { name: "Preview", exact: true }).click();
        assert.equal((await preview).status(), 200);
      } finally {
        await page.close();
      }
    }
    assert.equal(sql(db, "SELECT count(*) FROM gap_save_receipt"), "0");
  });
}

async function reviewWinningMoves(browser, stockfish) {
  const db = path.join(folder, "review.sqlite3");
  const mate = "7k/8/5KQ1/8/8/8/8/8 w - - 0 1";
  await withServer(candidate, db, async (origin, api) => {
    const repertoire = await addOpening(api, "Mate review", ["e2e4"]);
    const cycle = ["g6g1", "h8h7", "g1g6", "h7h8"];
    seedReport(db, "review", repertoire, mate.replace("0 1", "4 3"), [], { fen: mate, moves: cycle });
    const page = await browser.newPage();
    let popups = 0;
    page.on("popup", () => popups++);
    await page.context().route("https://lichess.org/**", route => route.fulfill({ body: "Lichess fixture" }));
    await page.route(origin + "/api/coverage", async route => route.fulfill({
      status: 503, json: { error: "Coverage model unavailable" },
    }));
    await page.addInitScript(key => localStorage.setItem(key, JSON.stringify({ report: "review", index: 0, pgn: "" })), journal);

    await openGaps(page, origin);
    await page.getByRole("button", { name: "Work on next gap" }).click();
    await page.getByRole("button", { name: "Retry review" }).waitFor();
    assert.equal(popups, 0);
    assert.equal(await page.getByRole("textbox", { name: "Paste PGN from Lichess" }).inputValue(), "");

    const worker = spawn(path.join(path.dirname(candidate), "tempo-tactic-worker"),
      ["watch", db, stockfish], { stdio: ["ignore", "ignore", "inherit"] });
    try {
      await waitFor(() => fs.existsSync(db.replace(/\.sqlite3$/, ".tq/engine")));
      const receive = page.waitForResponse(response => response.url().endsWith("/coverage/gaps/review") && response.status() === 200);
      await page.getByRole("button", { name: "Retry review" }).click();
      const reply = await (await receive).json();
      assert.equal(reply.status, "ranked");
      assert.equal(reply.winning_mate, true);
      assert.ok(reply.choices.length >= 2);
      assert.equal(reply.choices[0].score.moves, 1);
      assert.ok(reply.choices.every(choice => choice.score.winner === "white" && choice.example === null));

      const last = reply.choices.at(-1);
      const table = page.getByRole("table", { name: "Candidate replies" });
      await table.getByText("Recommended", { exact: false }).waitFor();
      await table.getByRole("button", { name: "Move", exact: true }).click();
      await table.locator('th[aria-sort="ascending"]').waitFor();
      const next = page.getByRole("navigation", { name: "Candidate replies pages" }).getByRole("button", { name: "Next" });
      const lastMove = table.getByRole("button", { name: last.san, exact: true });
      while (!await lastMove.count()) await next.click();
      await lastMove.click();
      await page.getByRole("button", { name: "Use reply", exact: true }).click();
      const draft = await page.getByRole("textbox", { name: "Paste PGN from Lichess" }).inputValue();
      assert.ok(draft.includes(mate) && draft.includes("Qg1 Kh7 2. Qg6+ Kh8 3. " + last.san));
      assert.equal(sql(db, "SELECT count(*) FROM gap_save_receipt"), "0");
      const optional = page.getByRole("link", { name: "Extend staged reply in Lichess" });
      assert.ok(decodeURIComponent(await optional.getAttribute("href")).includes(last.san.replaceAll("+", "")));
      assert.equal(popups, 0);
      const opened = page.waitForEvent("popup");
      await optional.click();
      await (await opened).close();

      const { Chess } = require("../ui/node_modules/chess.js");
      const extended = new Chess();
      extended.loadPgn(draft);
      assert.ok(extended.moves().length > 0);
      extended.move(extended.moves()[0]);
      const editor = page.getByRole("textbox", { name: "Paste PGN from Lichess" });
      await editor.clear();
      await editor.fill(extended.pgn());
      const preview = page.waitForResponse("**/api/coverage/preview");
      await page.getByRole("button", { name: "Preview", exact: true }).click();
      const previewed = await (await preview).json();
      assert.equal(previewed.new_replies, 1);
      assert.deepEqual(previewed.responses.map(response => response.move), [last.first_move]);
      await page.getByRole("button", { name: "Save to repertoire", exact: true }).click();
      await page.getByText("Continuation saved.", { exact: true }).waitFor();
      assert.equal(sql(db, "SELECT count(*) FROM gap_save_receipt"), "1");
      assert.equal((await api("coverage/gaps/review", { report: "review", gap: 0 })).status, "covered");
    } finally {
      if (worker.exitCode === null && worker.signalCode === null) {
        const stopped = once(worker, "exit");
        worker.kill();
        await stopped;
      }
      await page.close();
    }
  });
}

async function previousGapsOnRetainedData(browser, source) {
  const db = path.join(folder, "retained.sqlite3");
  execFileSync("sqlite3", ["-readonly", source, ".backup " + quoted(db)]);
  const before = sql(db, "SELECT count(*) FROM gap_save_receipt");
  const beforeApply = sql(db, "SELECT count(*) FROM applied_forecast");
  const learning = sql(db, "SELECT count(*) FROM learning");
  const attempt = sql(db, "SELECT active FROM study");
  const commands = await withServer(predecessor, db, async (_origin, api) => {
    const repertoire = await addOpening(api, "Gap review predecessor qualification", ["e2e4", "e7e5", "g1f3"]);
    const draft = { report: "qualification-lost-ack", gap: 0, pgn: "1. Nf3 Nc6 2. d4 *" };
    seedReport(db, draft.report, repertoire, anchor, ["g1f3", "b8c6"]);
    const accepted = { draft, command: (await api("coverage/preview", draft)).command };
    const receipt = await api("coverage/save", accepted);
    const next = { report: "qualification-undelivered", gap: 0, pgn: "1. Nf3 Nc6 2. d4 d5 3. Nc3 *" };
    seedReport(db, next.report, repertoire, anchor, ["g1f3", "b8c6"]);
    const pending = { draft: next, command: (await api("coverage/preview", next)).command };
    const replacements = [];
    const applications = [];
    for (const delivery of ["accepted", "undelivered"]) {
      const replaceRoute = ["g1f3", "b8c6", "e2e4"];
      const replaceBook = await addOpening(api, "Predecessor replace " + delivery, replaceRoute);
      await addOpening(api, "Equivalent saved line", replaceRoute, replaceBook);
      const draft = { report: "qualification-replace-" + delivery, gap: 0, pgn: "1. Nf3 Nc6 2. d4 *" };
      seedReport(db, draft.report, replaceBook, anchor, ["g1f3", "b8c6"]);
      const conflict = (await api("coverage/preview", draft)).conflicts[0];
      const choices = { [conflict.position]: conflict.proposed[0].movement };
      const { replacement } = await api("coverage/preview", { ...draft, replacements: choices });
      const { command, revision, line_revision } = replacement;
      const request = { draft, replacements: choices, command, revision, line_revision };
      replacements.push({ request, receipt: delivery === "accepted" ? await api("coverage/replace", request) : null });

      const applyReport = "qualification-apply-" + delivery;
      const applyBook = await addOpening(api, "Predecessor apply " + delivery, ["e2e4"]);
      seedReport(db, applyReport, applyBook, anchor, ["g1f3", "b8c6"]);
      const apply = { report: applyReport, command: require("node:crypto").randomUUID() };
      const path = "coverage/" + applyReport + "/apply";
      applications.push({ request: apply, receipt: delivery === "accepted" ? await api(path, apply) : null });
    }
    return { accepted, receipt, pending, replacements, applications };
  });
  execFileSync(candidate, ["migrate-games", db]);
  await withServer(candidate, db, async (origin, api) => {
    async function recover(request, path, expected, kind = "save") {
      const page = await browser.newPage();
      try {
        const draft = request.draft ?? { report: request.report, gap: 0, pgn: "" };
        await page.addInitScript(({ key, kind, request, draft }) => {
          localStorage.setItem(key, JSON.stringify({ report: draft.report, index: draft.gap, pgn: draft.pgn }));
          localStorage.setItem(key + "." + kind, JSON.stringify(request));
        }, { key: journal, kind, request, draft });
        await page.route(origin + "/api/coverage", route => route.abort());
        await openGaps(page, origin);
        const retry = page.getByRole("button", { name: kind === "apply" ? "Retry applying order" : "Retry same save" });
        const delivery = page.waitForResponse(origin + "/api/" + path);
        await retry.click();
        const reply = await delivery;
        const body = await reply.json();
        assert.equal(reply.status(), 200, JSON.stringify(body));
        const wire = { ...request };
        if (kind === "apply") delete wire.report;
        assert.deepEqual(reply.request().postDataJSON(), wire);
        if (expected) assert.deepEqual(body, expected);
        await retry.waitFor({ state: "detached" });
        assert.deepEqual(await api(path, wire), body);
      } finally {
        await page.close();
      }
    }
    await recover(commands.accepted, "coverage/save", commands.receipt);
    await recover(commands.pending, "coverage/save", null);
    for (const replacement of commands.replacements) {
      await recover(replacement.request, "coverage/replace", replacement.receipt);
    }
    for (const apply of commands.applications) {
      await recover(apply.request, "coverage/" + apply.request.report + "/apply", apply.receipt, "apply");
    }
    assert.equal(sql(db, "SELECT count(*) FROM gap_save_receipt"), String(Number(before) + 4));
    assert.equal(sql(db, "SELECT count(*) FROM applied_forecast"), String(Number(beforeApply) + 2));
    assert.equal(sql(db, "SELECT count(*) FROM learning"), learning);
    assert.equal(sql(db, "SELECT active FROM study"), attempt);
    assert.equal(sql(db, "PRAGMA integrity_check"), "ok");
    assert.equal(sql(db, "PRAGMA foreign_key_check"), "");
  });
  console.log("Both previous-release Gaps Save, Replace, and Apply delivery states passed in Chromium on a retained-data copy.");
}

async function previousCommands() {
  const db = path.join(folder, "predecessor.sqlite3");
  const commands = await withServer(predecessor, db, async (_origin, api) => {
    const repertoire = await addOpening(api, "Original", ["e2e4", "e7e5", "g1f3"]);
    const board = await api("study/next", {});
    assert.equal(board.kind, "opening");
    const expectedMove = JSON.parse(sql(db, "SELECT c.answers FROM cards c JOIN attempts a ON a.card_id=c.id WHERE a.id=(SELECT active FROM study);"))[0];
    const study = { attempt: board.attempt, dataset: board.dataset, played: expectedMove };
    const answer = await api("study/answer", study);
    const next = await api("study/next", { after: board.attempt, dataset: board.dataset });
    const nextMove = JSON.parse(sql(db, "SELECT c.answers FROM cards c JOIN attempts a ON a.card_id=c.id WHERE a.id=(SELECT active FROM study);"))[0];
    const pendingStudy = { attempt: next.attempt, dataset: next.dataset, played: nextMove };
    seedReport(db, "accepted", repertoire, anchor, ["g1f3", "b8c6"]);
    const draft = { report: "accepted", gap: 0, pgn: "1. Nf3 Nc6 2. d4 *" };
    const { command } = await api("coverage/preview", draft);
    const accepted = { draft, command };
    const receipt = await api("coverage/save", accepted);
    seedReport(db, "pending", repertoire, anchor, ["g1f3", "b8c6"]);
    const pendingDraft = { report: "pending", gap: 0, pgn: "1. Nf3 Nc6 2. d4 d5 3. Nc3 *" };
    const pending = { draft: pendingDraft, command: (await api("coverage/preview", pendingDraft)).command };
    return { accepted, receipt, pending, study, answer, pendingStudy };
  });
  execFileSync(candidate, ["migrate-games", db]);
  assert.equal(sql(db, "PRAGMA integrity_check;"), "ok");
  assert.equal(sql(db, "PRAGMA foreign_key_check;"), "");
  await withServer(candidate, db, async (_origin, api) => {
    assert.deepEqual(await api("coverage/save", commands.accepted), commands.receipt);
    assert.deepEqual(await api("study/answer", commands.study), commands.answer);
    const pendingAnswer = await api("study/answer", commands.pendingStudy);
    assert.equal(pendingAnswer.rating, "Good");
    assert.deepEqual(await api("study/answer", commands.pendingStudy), pendingAnswer);
    const accepted = await api("coverage/save", commands.pending);
    assert.deepEqual(await api("coverage/save", commands.pending), accepted);
    assert.equal(sql(db, "SELECT count(*) FROM gap_save_receipt;"), "2");
  });
}

(async () => {
  let browser;
  try {
    browser = await chromium.launch({ executablePath: chrome, headless: true });
    if (mode === "--predecessor-only") {
      await previousCommands();
      await previousGapsOnRetainedData(browser, retainedDatabase);
      return;
    }
    if (selectedCase) {
      await cases[selectedCase](browser);
      console.log(`Gaps ${selectedCase} passed in Chromium.`);
      return;
    }
    await saveProgressAcrossVisibility(browser);
    await saveReplyAcrossViews(browser, true);
    await saveReplyAcrossViews(browser, false);
    await applyReplyAcrossViews(browser);
    await pageCoalescing(browser);
    await pageFreshness(browser);
    await laterGapAcrossTabs(browser);
    await browserFlow(browser);
    await cancelledScans(browser);
    await boundedPickerAndOptionalReview(browser);
    if (stockfish) await reviewWinningMoves(browser, stockfish);
    console.log("Gaps progress, conflict resolution, and recovery passed in Chromium.");
  } finally {
    try { await browser?.close(); } finally { fs.rmSync(folder, { recursive: true, force: true }); }
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
