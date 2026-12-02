const { spawnFixture, stopFixture } = require("./qualification_process.cjs");
// Use only disposable copies. Usage is documented in README.md.
const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const { once } = require("node:events");
const fs = require("node:fs");
const os = require("node:os");
const net = require("node:net");
const path = require("node:path");
const { chromium } = require("playwright-core");

const args = process.argv.slice(2);
const openingReviewOnly = args[0] === "--opening-review-only";
const forkReviewOnly = args[0] === "--fork-review-only";
const comparisonOnly = args[0] === "--comparison-only";
if (openingReviewOnly || forkReviewOnly || comparisonOnly) args.shift();
const [candidate, predecessor, snapshot] = args.map(value => path.resolve(value));
assert(candidate && Boolean(predecessor) === Boolean(snapshot), "Supply CANDIDATE [PREDECESSOR SNAPSHOT]");
const root = fs.mkdtempSync(path.join(os.tmpdir(), "tempo-feedback-"));
const start = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
const blackStart = "rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 27";
const whitePgn = '[White "WhiteFeedback"]\n[Black "Guest"]\n\n1. e4 e5 2. Nf3 Nc6 3. Bb5 a6 1/2-1/2';
const blackPgn = '[White "Guest"]\n[Black "BlackFeedback"]\n[SetUp "1"]\n' +
  '[FEN "' + blackStart + '"]\n\n27... e5 28. Nf3 Nc6 1/2-1/2';

const quote = value => "'" + String(value).replaceAll("'", "''") + "'";
function sql(db, statement) {
  return execFileSync("sqlite3", ["-cmd", ".timeout 3000", db, statement], { encoding: "utf8" }).trim();
}
function jobStatus(db, id) {
  return sql(db, "SELECT status FROM jobs WHERE id=" + Number(id));
}
async function waitFor(check, description) {
  const end = Date.now() + 25000;
  do {
    const result = await check();
    if (result) return result;
    await new Promise(resolve => setTimeout(resolve, 30));
  } while (Date.now() < end);
  throw new Error("Timed out waiting for " + description);
}
async function serve(binary, db, run, worker = true) {
  const service = spawnFixture(binary, ["serve", db, "0", ...(worker ? [] : ["--no-worker"])],
    { stdio: ["ignore", "pipe", "inherit"] });
  let address = "";
  service.stdout.on("data", chunk => { address += chunk; });
  try {
    const origin = await waitFor(() => {
      assert.equal(service.exitCode, null, "fixture service exited");
      return address.match(/http:\/\/127\.0\.0\.1:\d+/)?.[0];
    }, "candidate listener");
    const api = async (endpoint, body) => {
      for (let attempt = 0; ; attempt++) {
        const reply = await fetch(origin + "/api/" + endpoint, {
          signal: AbortSignal.timeout(6000),
          ...(body === undefined ? {} : {
            method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
          }),
        });
        const data = await reply.json();
        const readBusy = body === undefined && data?.code === "view_unavailable";
        const uploadBusy = endpoint === "games/uploads" && data?.code === "staging_unavailable";
        if ((readBusy || uploadBusy) && attempt < 10) {
          await new Promise(resolve => setTimeout(resolve, 50));
          continue;
        }
        assert.equal(reply.ok, true, endpoint + " " + JSON.stringify(data));
        return data;
      }
    };
    await run({ origin, api });
  } finally {
    await stopFixture(service, { requireAcknowledgement: binary === candidate });
  }
}

const choicesPath = game => "games/archive/" + encodeURIComponent(game) + "/repertoires";
const feedbackPath = (game, book) => "games/archive/" + encodeURIComponent(game) + "/feedback/" + encodeURIComponent(book);
function addLine(api, name, color, moves, { fen = start, start_at = 0 } = {}) {
  return api("openings", { name, color, start_at, route: { fen, moves } }).then(result => result.id);
}
async function importGame(api, db, username, pgn) {
  const { id } = await api("games/uploads", { username, pgn });
  await waitFor(() => jobStatus(db, id) === "done", "PGN acceptance");
}
async function drained(db) {
  await waitFor(() => sql(db, "SELECT count(*) FROM jobs WHERE status IN ('queued','running')") === "0",
    "background turns");
}
async function enterGames(page, origin) {
  await page.goto(origin);
  await page.getByRole("button", { name: "Games", exact: true }).click();
}
function panel(page) {
  return page.getByRole("region", { name: "Repertoire feedback" });
}
function chooseGame(page, label) {
  return page.getByRole("button", { name: label }).first().click();
}
async function openComparison(page) {
  await panel(page).getByText("Your move comparison", { exact: true }).click();
}
async function chooseBook(page, value) {
  const select = panel(page).getByRole("combobox", { name: "Repertoire", exact: true });
  if (await select.inputValue() !== value) {
    await select.selectOption(value);
  }
  if (!(await panel(page).locator("details").evaluate(node => node.open))) await openComparison(page);
}
function count(page, text) {
  return panel(page).getByText(text, { exact: true }).waitFor();
}
function studyState(db) {
  return ["learning", "attempts", "study", "study_work", "prepared_queue", "prepared_queue_state",
    "queue_pending", "queue_issued", "daily_due", "daily_new"]
    .map(table => sql(db, "SELECT * FROM " + table + " ORDER BY rowid"));
}

async function holdFeedbackRead(page, pathname) {
  let release, accepted;
  const held = new Promise(resolve => { release = resolve; });
  const intercepted = new Promise(resolve => { accepted = resolve; });
  await page.route("**/api/" + pathname + "*", async route => {
    const reply = await route.fetch();
    accepted();
    await held;
    await route.fulfill({ response: reply }).catch(() => {});
  }, { times: 1 });
  await intercepted;
  return release;
}

async function openingReviewFlow(browser) {
  const db = path.join(root, "opening-review.sqlite3");
  const page = await browser.newPage({ viewport: { width: 1130, height: 880 } });
  page.setDefaultTimeout(6000);
  const requests = [];
  page.on("request", request => {
    const url = new URL(request.url());
    requests.push([request.method(), url.pathname, url.search]);
  });
  const line = ["e2e4", "e7e5", "g1f3", "b8c6", "f1c4", "g8f6", "d2d3"];
  const reviewPath = (game, book) => "games/archive/" + game + "/opening-review/" + book;
  const archive = (opponent, moves, result = "1/2-1/2") =>
    `[White "Alex"]\n[Black "${opponent}"]\n[Result "${result}"]\n\n${moves} ${result}`;
  let book;
  await serve(candidate, db, async ({ api }) => {
    await api("settings/new-openings", {
      paused: false, ordering: "standard", opening_limit: 0, tactic_limit: 0,
    });
    await importGame(api, db, "Alex", archive("Morgan", "1. e4 e5 2. Nf3 Nc6 3. Bb5 a6"));
    await importGame(api, db, "Alex", archive("Riley", "1. e4 e5 2. Nf3 Nf6 3. Nxe5 d6"));
    await importGame(api, db, "Alex", archive("Jordan", "1. e4 e5 2. Nf3 Nc6 3. Bc4 Nf6 4. d3"));
    await importGame(api, db, "Alex", archive("Casey", "1. f3 e5 2. g4 Qh4#", "0-1"));
    await drained(db);
    book = await addLine(api, "Italian Game", "white", line);
  });

  // Replay and opening review require no comparison report or running worker.
  await serve(candidate, db, async ({ origin, api }) => {
    const before = sql(db, "SELECT count(*) FROM jobs");
    assert.equal(sql(db, "SELECT count(*) FROM repertoire_feedback"), "0");
    await enterGames(page, origin);
    const games = page.getByRole("table", { name: "Game archive" });
    await games.getByRole("button", { name: /Alex vs Morgan/ }).waitFor();
    requests.length = 0;
    const gameHeader = games.getByRole("button", { name: "Game", exact: true });
    await gameHeader.focus();
    await gameHeader.press("Enter");
    assert.deepEqual(await games.locator("tbody tr td:first-child").allTextContents(),
      ["Alex vs Casey", "Alex vs Jordan", "Alex vs Morgan", "Alex vs Riley"]);
    assert.equal(requests.filter(([, route]) => route === "/api/games" || route.startsWith("/api/games/archive/")).length, 0);
    await chooseGame(page, /Alex vs Morgan/);
    await panel(page).getByRole("heading", { name: "You missed a repertoire move" }).waitFor();
    assert.match(await panel(page).innerText(), /You played 3\. Bb5\. Prepared: Bc4\./);
    await panel(page).getByRole("button", { name: "Review missed move" }).click();
    await page.getByText("Position 4 of 6", { exact: true }).waitFor();
    await count(page, "Board before your move.");

    await chooseGame(page, /Alex vs Riley/);
    await panel(page).getByRole("heading", { name: "Opponent played an uncovered reply" }).waitFor();
    assert.match(await panel(page).innerText(), /Opponent played 2\.\.\. Nf6\. Covered replies: Nc6\./);
    await count(page, "Your moves followed the repertoire up to this reply.");
    await panel(page).getByRole("button", { name: "Review uncovered reply" }).click();
    await page.getByText("Position 4 of 6", { exact: true }).waitFor();
    await count(page, "Board after the opponent’s reply.");
    assert.equal(await page.getByRole("button", { name: "Nf6", exact: true }).getAttribute("class"), "selected");

    await chooseGame(page, /Alex vs Jordan/);
    await count(page, "Played the repertoire through the saved line or end of the game.");
    assert.deepEqual(requests.filter(([method, route]) =>
      method !== "GET" || route.includes("/feedback/")
    ), []);
    assert.equal(requests.filter(([, route, search]) => route.includes("/opening-review/") && !search).length, 3);
    assert.equal(sql(db, "SELECT count(*) FROM jobs"), before);
    assert.equal(sql(db, "SELECT count(*) FROM attempts"), "0");

    // Revalidate the selected pair without leaving it after another client saves a line.
    await chooseGame(page, /Alex vs Riley/);
    await panel(page).getByRole("heading", { name: "Opponent played an uncovered reply" }).waitFor();
    const beforeAuthoring = studyState(db);
    const author = await browser.newPage({ viewport: { width: 1130, height: 880 } });
    const authorRequests = [];
    author.on("request", request => authorRequests.push(new URL(request.url()).pathname));
    await enterGames(author, origin);
    await chooseGame(author, /Alex vs Riley/);
    await author.getByText("Position 0 of 6", { exact: true }).waitFor();
    await panel(author).getByRole("button", { name: "Add line for Nf6" }).click({ timeout: 4000 });
    const draftHeading = author.getByRole("heading", { name: "New line after 2... Nf6" });
    await draftHeading.waitFor();
    for (const viewport of [{ width: 700, height: 650 }, { width: 1130, height: 880 }]) {
      assert.ok(await draftHeading.evaluate(heading => document.activeElement === heading),
        "The authoring handoff focuses its heading");
      await author.setViewportSize(viewport);
      await author.waitForFunction(width => innerWidth === width, viewport.width);
    }
    assert.ok(await draftHeading.evaluate(heading => document.activeElement === heading),
      "Resizing preserves the focused authoring heading");
    assert.equal(await author.getByRole("combobox", { name: /^Repertoire/ }).inputValue(), book + "/white");
    assert.equal(authorRequests.filter(path => path.endsWith("/similar-moves") || path.endsWith("/engine-moves")).length, 0);
    assert.deepEqual(studyState(db), beforeAuthoring);
    const board = await author.locator("cg-board").boundingBox();
    for (const [file, rank] of [[5, 3], [4, 5]]) {
      await author.mouse.click(board.x + (file + .5) * board.width / 8,
        board.y + (8 - rank + .5) * board.height / 8);
    }
    await author.getByLabel("Line name (required)").fill("Petrov Defense");
    const refreshed = page.waitForResponse(response =>
      response.url().includes("/opening-review/") && response.url().includes("known_basis="));
    await author.getByRole("button", { name: "Add line", exact: true }).click();
    await author.getByText("Line is in your repertoire. New responses enter the next daily queue.").waitFor();
    await author.getByLabel("Line name (required)").fill("Duplicate name");
    const duplicate = author.waitForResponse(response => response.url() === origin + "/api/openings"
      && response.request().method() === "POST");
    await author.getByRole("button", { name: "Add line", exact: true }).click();
    assert.equal((await duplicate).status(), 200);
    await author.getByText("Line is in your repertoire. New responses enter the next daily queue.").waitFor();
    const saved = await api("openings/repertoires/" + encodeURIComponent(book) + "/white/lines");
    assert.equal(saved.length, 2);
    assert.equal(saved.some(item => item.name === "Duplicate name"), false);
    const addition = saved.find(line => line.name === "Petrov Defense");
    assert.equal(addition.repertoire_id, book);
    assert.equal(addition.start_at, 4);
    assert.deepEqual(addition.route.moves, ["e2e4", "e7e5", "g1f3", "g8f6", "f3e5"]);
    assert.deepEqual(saved.find(item => item.name === "Italian Game").route.moves, line);
    assert.equal(sql(db, "SELECT count(*) FROM attempts"), "0");
    assert.equal(sql(db, "SELECT count(*) FROM learning"), "0");
    await author.close();
    await refreshed;
    await count(page, "Played the repertoire through the saved line or end of the game.");
    const riley = (await api("games")).find(game => game.black === "Riley");
    assert.equal((await api(reviewPath(riley.id, book))).outcome, "followed");

    const terminal = await addLine(api, "Fool's mate sibling", "white", ["f2f3", "e7e5", "g2g4", "d7d6"]);
    await chooseGame(page, /Alex vs Casey/);
    await panel(page).getByRole("combobox", { name: "Repertoire", exact: true }).selectOption(terminal);
    await count(page, "No legal reply from this position.");
    assert.equal(await panel(page).getByRole("button", { name: /Add line for/ }).count(), 0);
    await panel(page).getByRole("button", { name: "Review uncovered reply" }).click();
    await page.getByText("Position 4 of 4", { exact: true }).waitFor();
    assert.equal(sql(db, "PRAGMA quick_check"), "ok");
  }, false);
  await page.close();
  console.log("Mounted Games reviews passed learner departure, opponent departure, authored branch change and worker independence.");
}

async function fixtureFlow(browser) {
  const db = path.join(root, "fixtures.sqlite3");
  let whiteGame, blackGame, italian, ruy, empty, black;
  await serve(candidate, db, async ({ api }) => {
    await importGame(api, db, "WhiteFeedback", whitePgn);
    await importGame(api, db, "BlackFeedback", blackPgn);
    await drained(db);
    const archive = await api("games");
    whiteGame = archive.find(row => row.learner_color === "white").id;
    blackGame = archive.find(row => row.learner_color === "black").id;
    italian = await addLine(api, "Feedback Italian", "white", ["e2e4", "e7e5", "f1c4"]);
    ruy = await addLine(api, "Feedback Ruy", "white", ["e2e4", "e7e5", "g1f3"]);
    empty = await addLine(api, "Feedback unassessed", "white", ["g1f3", "d7d5", "g2g3"], { start_at: 2 });
    black = await addLine(api, "Feedback Black", "black", ["c7c5"], { fen: blackStart });
  });

  const page = await browser.newPage({ viewport: { width: 1130, height: 880 } });
  page.on("pageerror", error => console.error("Browser error", error.message));
  const button = (name) => panel(page).getByRole("button", { name, exact: true });
  await serve(candidate, db, async ({ origin, api }) => {
    await enterGames(page, origin);
    await chooseGame(page, /WhiteFeedback vs Guest/);
    const select = panel(page).getByRole("combobox", { name: "Repertoire", exact: true });
    await select.waitFor({ timeout: 4000 }).catch(async error => {
      console.error(await page.locator("main").innerText());
      throw error;
    });
    assert.equal(await select.inputValue(), "", "multiple choices require explicit selection");
    assert.equal(await select.locator("option").count(), 4);
    await chooseBook(page, italian);
    await button("Compare game").click();
    await count(page, "Comparison queued.");
    await page.getByRole("button", { name: "Next move", exact: true }).click();
    await page.getByText("Position 1 of 6", { exact: true }).waitFor();
    const addressed = await api(feedbackPath(whiteGame, italian));
    assert.equal(addressed.generation, 1);
    assert.equal(addressed.report, null);
    assert.equal(sql(db, "SELECT count(*) FROM jobs WHERE operation='scan'"), "0");

    await chooseGame(page, /Guest vs BlackFeedback/);
    await openComparison(page);
    await button("Compare game").waitFor();
    assert.equal(await select.inputValue(), black, "only applicable repertoire defaults");
    await button("Compare game").click();
    await count(page, "Comparison queued.");
  }, false);

  await serve(candidate, db, async ({ origin, api }) => {
    await drained(db);
    await enterGames(page, origin);
    await chooseGame(page, /WhiteFeedback vs Guest/);
    await chooseBook(page, italian);
    await count(page, "1 of 2 repertoire decisions followed — 50.0%");
    await count(page, "1 mismatch. 1 unassessed learner move.");
    const decisions = panel(page).getByRole("table", { name: "Repertoire decisions" });
    assert.equal(await decisions.locator("tbody tr").count(), 1);
    await button("First repertoire mismatch").click();
    await page.getByText("Position 2 of 6", { exact: true }).waitFor();
    assert.match(await panel(page).locator(".feedback-position").innerText(), /Played Nf3 · Repertoire Bc4/);
    await button("All assessed").click();
    assert.equal(await decisions.locator("tbody tr").count(), 2);
    await decisions.getByRole("button", { name: "Played", exact: true }).click();
    await decisions.getByRole("button", { name: "Played", exact: true }).click();
    assert.deepEqual(await decisions.locator("tbody tr td:nth-child(2)").allTextContents(), ["Nf3", "e4"]);
    assert.equal(await decisions.getByRole("button", { name: "View position at 2. Nf3" }).getAttribute("aria-pressed"), "true");
    await decisions.getByRole("button", { name: "View position at 1. e4" }).click();
    await page.getByText("Position 0 of 6", { exact: true }).waitFor();
    await button("Unassessed").click();
    await panel(page).getByRole("button", { name: "View position at 3. Bb5", exact: true }).click();
    await page.getByText("Position 4 of 6", { exact: true }).waitFor();
    assert.match(await panel(page).locator(".feedback-position").innerText(), /No move was prepared for you here/);

    const revealOldBook = await holdFeedbackRead(page, feedbackPath(whiteGame, italian));
    await chooseBook(page, empty);
    await button("Compare game").waitFor();
    revealOldBook();
    await button("Compare game").click();
    await count(page, "No comparable repertoire decisions.");
    assert.doesNotMatch(await panel(page).innerText(), /\d+\.\d%/);

    await chooseGame(page, /Guest vs BlackFeedback/);
    await openComparison(page);
    await count(page, "0 of 1 repertoire decisions followed — 0.0%");
    await page.getByRole("button", { name: "Next move", exact: true }).click();
    await page.getByText("Position 1 of 3", { exact: true }).waitFor();
    await button("First repertoire mismatch").click();
    await page.getByText("Position 0 of 3", { exact: true }).waitFor();
    assert.match(await panel(page).locator(".feedback-position").innerText(), /27\.\.\. Played e5 · Repertoire c5/);
    assert.equal((await api(choicesPath(blackGame))).choices.length, 1);
    const revealOldGame = await holdFeedbackRead(page, feedbackPath(blackGame, black));
    await chooseGame(page, /WhiteFeedback vs Guest/);
    await chooseBook(page, italian);
    await count(page, "1 of 2 repertoire decisions followed — 50.0%");
    revealOldGame();
    await button("First repertoire mismatch").click();
    await page.getByText("Position 2 of 6", { exact: true }).waitFor();
    await page.getByRole("button", { name: "Add line from board position", exact: true }).click();
    await page.getByRole("heading", { name: "Openings", exact: true }).waitFor();

    await page.getByRole("button", { name: "Games", exact: true }).click();
    await chooseGame(page, /WhiteFeedback vs Guest/);
    await chooseBook(page, italian);
    const previous = await api(feedbackPath(whiteGame, italian));
    sql(db, `UPDATE cards SET answers='["g1f3"]', answer_version=(SELECT answer_version FROM cards
      WHERE repertoire_id=${quote(ruy)} AND answers='["g1f3"]') WHERE repertoire_id=${quote(italian)}
      AND answers='["f1c4"]';
      CREATE TRIGGER fixture_report_failure BEFORE UPDATE OF report ON repertoire_feedback
      WHEN NEW.repertoire_id=${quote(italian)} BEGIN SELECT RAISE(ABORT,'fixture comparison failed'); END;`);
    await button("Refresh comparison").click();
    await button("Retry comparison").waitFor();
    await count(page, "1 of 2 repertoire decisions followed — 50.0%");
    await button("First repertoire mismatch").click();
    assert.match(await panel(page).locator(".feedback-position").innerText(), /Repertoire Bc4/);
    sql(db, "DROP TRIGGER fixture_report_failure");

    const checkpoint = () => sql(db, `SELECT j.upload_file FROM repertoire_feedback f JOIN jobs j ON j.id=f.job_id
      WHERE f.game_id=${quote(whiteGame)} AND f.repertoire_id=${quote(italian)}`);
    const sealed = checkpoint();
    assert.match(sealed, /^[0-9a-f]{32}$/);
    const stagedPath = path.join(db.replace(/\.sqlite3$/, ".uploads"), sealed);
    const heldPath = stagedPath + ".held-for-test";
    fs.renameSync(stagedPath, heldPath);
    fs.mkdirSync(stagedPath);
    try {
      // Opening the path succeeds but reading returns a real filesystem error.
      await button("Retry comparison").click();
      await count(page, "Could not read the sealed comparison. Retry to resume it.");
      assert.equal(checkpoint(), sealed, "temporary I/O failure lost the sealed checkpoint");
    } finally {
      fs.rmdirSync(stagedPath);
      fs.renameSync(heldPath, stagedPath);
    }
    await api("openings", {
      name: "Added after sealing", color: "white", start_at: 2,
      route: { fen: start, moves: ["g1f3", "g8f6", "g2g3"] },
      destination: { kind: "existing", repertoire_id: italian },
    });
    await chooseBook(page, ruy);
    await button("Compare game").waitFor();
    await chooseBook(page, italian);
    await button("Retry comparison").click();
    await count(page, "2 of 2 repertoire decisions followed — 100.0%");
    await count(page, "Compared with an earlier version of your repertoire.");
    await button("Refresh comparison").click();
    await count(page, "2 of 2 repertoire decisions followed — 100.0%");
    await count(page, "Compared with your current repertoire.");
    assert.equal((await api(feedbackPath(whiteGame, italian))).generation, previous.generation + 4);

    const before = studyState(db);
    await importGame(api, db, "AutoFeedback", whitePgn.replace("WhiteFeedback", "AutoFeedback"));
    await drained(db);
    const auto = (await api("games")).find(row => row.white === "AutoFeedback").id;
    for (const book of [italian, ruy, empty]) assert((await api(feedbackPath(auto, book))).current);
    const backfill = await api("games/jobs", { provider: "archive", operation: "scan" });
    await waitFor(() => jobStatus(db, backfill.id) === "done", "archive backfill");
    assert((await api(feedbackPath(whiteGame, ruy))).current);
    const counts = sql(db, "SELECT count(*), sum(generation) FROM repertoire_feedback");
    const repeated = await api("games/jobs", { provider: "archive", operation: "scan" });
    await waitFor(() => jobStatus(db, repeated.id) === "done", "repeated backfill");
    assert.equal(sql(db, "SELECT count(*), sum(generation) FROM repertoire_feedback"), counts);
    assert.deepEqual(studyState(db), before, "feedback changed Study storage");
    await chooseGame(page, /AutoFeedback vs Guest/);
    await openComparison(page);
    await count(page, "2 of 2 repertoire decisions followed — 100.0%");
    assert.equal(await panel(page).getByRole("combobox", { name: "Repertoire" }).inputValue(), italian);
  });
  await page.close();
  console.log("Packaged Games passed individual comparison, replay, state and race checks, import, backfill, and Study storage isolation.");
}

async function predecessorFlow(browser) {
  const db = path.join(root, "retained.sqlite3");
  fs.copyFileSync(snapshot, db);
  assert.equal(sql(db, "PRAGMA user_version"), "18");
  let selected, book, legacyJob, legacyPly, asset;
  await serve(predecessor, db, async ({ api }) => {
    const archive = await api("games");
    for (const game of archive) {
      const facts = sql(db, `SELECT m.repertoire_id, m.ply, m.position_id, m.answer_version, m.played_move
        FROM mismatches m JOIN repertoire_choices c ON c.repertoire_id=m.repertoire_id
        WHERE m.game_id=${quote(game.id)} AND c.color=${quote(game.learner_color)} LIMIT 1`);
      if (!facts) continue;
      const [repertoire, ply, position, answer_version, played] = facts.split("|");
      selected = game;
      book = repertoire;
      legacyPly = Number(ply);
      const saved = { Repertoire: { ply: legacyPly, position, repertoire, answer_version, played } };
      const bytes = JSON.stringify(saved) + "\n";
      // Model a schema-18 scan after its first committed record, holding the
      // exact file and byte checkpoint needed to finish the next record.
      asset = "88887777666655554444333322221111";
      const staging = db.replace(/\.sqlite3$/, ".uploads");
      fs.mkdirSync(staging, { recursive: true });
      fs.writeFileSync(path.join(staging, asset), bytes + bytes);
      legacyJob = Number(sql(db, `INSERT INTO jobs(provider,username,operation,status)
        VALUES ('pgn','fixture','upload','done');
        INSERT INTO jobs(provider,username,operation,status,parent_id,detector_game,detector_version,upload_file,window_offset)
        VALUES ('archive','','compare_new','running',last_insert_rowid(),${quote(game.id)},1,${quote(asset)},${Buffer.byteLength(bytes)})
        RETURNING id;`));
      sql(db, `INSERT INTO job_games(job_id,game_id,scanned) VALUES (${legacyJob},${quote(game.id)},0);`);
      break;
    }
    assert(selected, "Retained first archive page needs a real game with earlier mismatch observations");
  }, false);
  const checkpoint = sql(db, "SELECT detector_version,detector_game,upload_file,window_offset FROM jobs WHERE id=" + legacyJob);
  execFileSync(candidate, ["migrate-games", db], { stdio: "pipe" });
  assert.equal(sql(db, "PRAGMA user_version"), "19");
  assert.equal(sql(db, "SELECT detector_version,detector_game,upload_file,window_offset FROM jobs WHERE id=" + legacyJob), checkpoint);
  assert.equal(sql(db, "PRAGMA integrity_check; PRAGMA foreign_key_check"), "ok");
  const page = await browser.newPage();
  await serve(candidate, db, async ({ origin, api }) => {
    await waitFor(() => jobStatus(db, legacyJob) === "done", "predecessor sealed scan");
    assert.equal(sql(db, "SELECT upload_file FROM jobs WHERE id=" + legacyJob), "");
    const older = await api(feedbackPath(selected.id, book));
    assert.equal(older.report, null);
    assert.equal(older.legacy_only, true);
    await enterGames(page, origin);
    await chooseGame(page, selected.white + " vs " + selected.black);
    const select = panel(page).getByRole("combobox", { name: "Repertoire", exact: true });
    await select.waitFor();
    const option = select.locator("option");
    while (!(await option.evaluateAll((rows, key) => rows.some(row => row.value === key), book))) {
      await panel(page).getByRole("button", { name: "More repertoires" }).click();
    }
    await chooseBook(page, book);
    await count(page, "Earlier mismatch findings are incomplete.");
    await panel(page).getByRole("button", { name: "Compare game", exact: true }).click();
    await count(page, "Compared with your current repertoire.");
    const report = (await api(feedbackPath(selected.id, book))).report;
    assert(report.followed + report.differed > 0, "retained game has assessed occurrences");
    assert.equal(report.followed + report.differed + report.unassessed, report.decisions.length);
    if (report.differed) {
      await panel(page).getByRole("button", { name: "First repertoire mismatch" }).click();
      const first = report.decisions.find(row => row.outcome === "differed");
      await page.getByText("Position " + first.ply + " of " + selected.route.moves.length, { exact: true }).waitFor();
    }
    console.log("Retained imported game compared in Chromium. " + report.followed + " followed, " +
      report.differed + " differed, " + report.unassessed + " unassessed. Schema-18 sealed work resumed.");
  });
  await page.close();
}

function tacticWorkerRequest(db, request) {
  return new Promise((resolve, reject) => {
    const socket = net.createConnection(db.replace(/\.sqlite3$/, ".tq") + "/io");
    let reply = "";
    socket.setEncoding("utf8");
    socket.setTimeout(3000, () => socket.destroy(new Error("Tactic worker fixture timed out")));
    socket.once("connect", () => socket.end(JSON.stringify(request)));
    socket.on("data", chunk => { reply += chunk; });
    socket.once("error", reject);
    socket.once("end", () => {
      try { resolve(JSON.parse(reply)); }
      catch (error) { reject(error); }
    });
  });
}
async function qualifyFork(db, ranking) {
  const { Chess } = require("../ui/node_modules/chess.js");
  const work = await waitFor(async () => {
    const response = await tacticWorkerRequest(db, { operation: "next" });
    return response.status === "ok" && response.work;
  }, "fork qualification input");
  assert.equal(work.kind, "fork");
  const board = new Chess(work.fen);
  const sign = board.turn() === "w" ? 1 : -1;
  const moves = board.moves({ verbose: true }).map(move => move.lan);
  assert(ranking.every(move => moves.includes(move)));
  const lines = [...ranking, ...moves.filter(move => !ranking.includes(move))].map((first_move, index) => ({
    first_move, score: { kind: "centipawns", white: sign * (750 - 80 * index) },
  }));
  return waitFor(async () => {
    const reply = await tacticWorkerRequest(db, {
      operation: "submit", work, evidence: { status: "evaluated", engine: "fixture", depth: work.depth, lines },
    });
    if (reply.status === "unavailable") return false;
    assert.equal(reply.status, "ok", JSON.stringify(reply));
    return reply.outcome;
  }, "fork qualification publication");
}

async function archiveAndJobsTables(browser, origin, game) {
  const page = await browser.newPage({ viewport: { width: 390, height: 844 } });
  page.setDefaultTimeout(6000);
  try {
    const pages = [];
    const rows = Array.from({ length: 50 }, (_, index) => ({
      ...game, id: String(index + 1).padStart(2, "0"),
      black: "Guest " + String(50 - index).padStart(2, "0"),
    }));
    await page.route(url => url.pathname === "/api/games", route => {
      const after = new URL(route.request().url()).searchParams.get("after");
      pages.push(after);
      return route.fulfill({ json: after === null ? rows : [game] });
    });
    await page.route(url => url.pathname === "/api/games/jobs", route => route.fulfill({ json: [
      { id: 12, provider: "pgn", status: "done", added: 1, existing: 0, rejected: 0 },
      { id: 11, provider: "chesscom", status: "failed", added: 0, existing: 0, rejected: 0,
        error: "Could not sync the selected account." },
    ] }));
    await page.route("**/api/games/jobs/11/retry", route => route.fulfill({ json: { id: 11 } }));
    await enterGames(page, origin);
    const archive = page.getByRole("table", { name: "Game archive" });
    const gameHeader = archive.getByRole("button", { name: "Game", exact: true });
    await gameHeader.click();
    const visibleRows = archive.locator("tbody tr");
    assert.equal(await visibleRows.count(), 20);
    assert.match(await visibleRows.first().innerText(), /Guest 01/);
    const pager = page.getByRole("navigation", { name: "Game archive pages" });
    await pager.getByRole("button", { name: "Next", exact: true }).click();
    assert.match(await visibleRows.first().innerText(), /Guest 21/);
    assert.deepEqual(pages, [null], "sort and local page turn issue no archive reads");
    const appended = page.waitForResponse(response => new URL(response.url()).searchParams.get("after") === "50");
    await page.getByRole("button", { name: "Load more", exact: true }).click();
    await appended;
    assert.deepEqual(pages, [null, "50"], "append uses the source cursor after display sorting");

    await page.getByText("Recent jobs", { exact: true }).click();
    const jobs = page.getByRole("table", { name: "Recent jobs" });
    await jobs.getByRole("button", { name: "Status", exact: true }).click();
    await jobs.getByRole("button", { name: "Status", exact: true }).click();
    const failed = jobs.locator("tbody tr").first();
    assert.match(await failed.innerText(), /Chess.com.*failed/s);
    const retried = page.waitForRequest("**/api/games/jobs/11/retry");
    await failed.getByRole("button", { name: "Retry", exact: true }).click();
    const request = await retried;
    assert.equal(request.method(), "POST");
    assert.deepEqual(request.postDataJSON(), {});
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
  } finally {
    await page.close();
  }
}

async function forkReviewFlow(browser) {
  const db = path.join(root, "fork-review.sqlite3");
  const page = await browser.newPage({ viewport: { width: 390, height: 844 } });
  page.setDefaultTimeout(10000);
  const fork = '[White "Learner"]\n[Black "Visitor"]\n[Site "https://lichess.org/fixture"]\n' +
    '[WhiteElo "1250"]\n[TimeControl "300+3"]\n[SetUp "1"]\n' +
    '[FEN "8/1r6/6k1/1N6/8/8/2r5/6K1 b - - 0 1"]\n\n1... Kf5 2. Nc7 Ke4 3. Nb5 1/2-1/2';
  await serve(candidate, db, async ({ origin, api }) => {
    await importGame(api, db, "Learner", fork);
    await drained(db);
    const initialDataset = (await api("context")).dataset;
    const initialPage = await api("games/forks?" + new URLSearchParams({ dataset: initialDataset }));
    const [archivedGame] = await api("games");
    await archiveAndJobsTables(browser, origin, archivedGame);
    const requests = [];
    page.on("request", request => requests.push(new URL(request.url())));
    try {
      await enterGames(page, origin);
      const openOrdinary = () => chooseGame(page, /Learner vs Visitor/);
      const forksTab = page.getByRole("button", { name: "Forks", exact: true });
      const allGamesTab = page.getByRole("button", { name: "All games", exact: true });
      const board = page.locator(".board-shell");
      const author = page.getByRole("button", { name: "Add line from board position", exact: true });
      const list = page.getByRole("region", { name: "Forks from imported games" });
      const forkPage = (url, dataset) => url.pathname === "/api/games/forks" &&
        url.searchParams.get("dataset") === dataset;
      async function assertNoReplay() {
        assert.equal(await board.count(), 0, "stale replay board");
        assert.equal(await author.count(), 0, "stale replay authoring control");
        assert.equal(await panel(page).count(), 0, "stale repertoire feedback");
      }

      await openOrdinary();
      await author.waitFor();
      await panel(page).waitFor();
      await forksTab.click();
      await list.getByText("0 fork moves · 0 games", { exact: true }).waitFor();

      // Let context observe replacement first, without a fork-list 409 clearing the old board.
      const oldForkPage = url => forkPage(url, initialDataset);
      await page.route(oldForkPage, route => route.fulfill({ json: initialPage }));
      const refreshedDataset = "refreshed-fixture";
      const refreshed = page.waitForResponse(response => forkPage(new URL(response.url()), refreshedDataset)
        && response.ok());
      sql(db, "UPDATE metadata SET dataset='refreshed-fixture'");
      await refreshed;
      await assertNoReplay();
      await page.unroute(oldForkPage);

      const replacement = '[White "Learner"]\n[Black "New opponent"]\n\n1. d4 d5 1/2-1/2';
      await importGame(api, db, "Learner", replacement);
      await drained(db);
      const replacementRows = (await api("games")).filter(game => game.black === "New opponent");
      assert.equal(replacementRows.length, 1);
      const gameList = url => url.pathname === "/api/games";
      await page.route(gameList, route => route.fulfill({
        status: 503, json: { code: "view_unavailable", error: "Archive list unavailable" },
      }));
      await allGamesTab.click();
      const retryList = page.getByRole("button", { name: "Retry list", exact: true });
      await retryList.waitFor();
      const oldRow = page.getByRole("button", { name: /Learner vs Visitor/ });
      assert.equal(await oldRow.count(), 0, "stale archive row after replacement read failed");
      await assertNoReplay();

      await page.unroute(gameList);
      await page.route(gameList, route => route.fulfill({ json: replacementRows }));
      await retryList.click();
      await chooseGame(page, /Learner vs New opponent/);
      assert.equal(await oldRow.count(), 0, "replacement archive cannot reopen an old game");
      await author.waitFor();
      await page.getByText("Position 0 of 2", { exact: true }).waitFor();
      await allGamesTab.click();
      assert.equal(await author.count(), 1, "ordinary replay remains open on the selected tab");
      await page.unroute(gameList);
      requests.length = 0;
      await forksTab.click();
      const firstForkRead = () => requests.findIndex(url => url.pathname === "/api/games/forks");
      const replayRead = url => /^\/api\/games\/archive\/[^/]+$/.test(url.pathname);
      await list.getByText("0 fork moves · 0 games", { exact: true }).waitFor();
      const rookQuery = url => url.pathname === "/api/games/forks" && url.searchParams.get("piece") === "rook";
      await page.route(rookQuery, route => route.fulfill({
        status: 503, json: { code: "view_unavailable", error: "This view is temporarily unavailable." },
      }), { times: 1 });
      await list.getByRole("combobox", { name: "Forking piece" }).selectOption("rook");
      await list.getByText("0 fork moves · 0 games", { exact: true }).waitFor();
      assert.equal(requests.filter(rookQuery).length, 2, "one automatic retry for the busy read");
      assert.equal(await list.getByRole("alert").count(), 0);
      await list.getByRole("button", { name: "Clear filters" }).click();
      await list.getByRole("combobox", { name: "Import source" }).selectOption("pgn");
      await list.getByRole("combobox", { name: "Website" }).selectOption("lichess");
      await list.getByRole("combobox", { name: "Your rating band" }).selectOption("1200");
      await list.getByRole("combobox", { name: "Time control" }).selectOption("blitz");
      assert.equal(await qualifyFork(db, ["b5d4", "b5d6"]), "published");
      const forks = list.getByRole("table", { name: "Fork results" });
      const row = forks.getByRole("button", { name: /Knight fork · Learner vs Visitor.*Ply 2 · b5d4/ });
      const alternative = forks.getByRole("button", { name: /Knight fork · Learner vs Visitor.*Ply 2 · b5d6/ });
      await list.getByText("1 fork move · 1 game", { exact: true }).waitFor();
      assert.equal(await alternative.count(), 0);
      const forkReads = requests.filter(url => url.pathname === "/api/games/forks").length;
      await forks.getByRole("button", { name: "Rating", exact: true }).click();
      assert.equal(await forks.getByRole("columnheader", { name: "Rating" }).getAttribute("aria-sort"), "ascending");
      assert.equal(requests.filter(url => url.pathname === "/api/games/forks").length, forkReads);
      assert.equal(requests.slice(firstForkRead()).filter(replayRead).length, 0);
      await row.click();
      await page.getByText("Position 1 of 4", { exact: true }).waitFor();
      const review = page.getByRole("region", { name: "Review fork" });
      assert.equal(await review.evaluate(panel => panel === document.activeElement), true);
      assert.ok(await review.evaluate(panel => {
        const replay = document.querySelector('[aria-label="Game moves"]');
        return panel.compareDocumentPosition(replay) & Node.DOCUMENT_POSITION_FOLLOWING;
      }));
      await review.getByRole("button", { name: "Played continuation · Nc7", exact: true }).click();
      await page.getByRole("button", { name: "Next move", exact: true }).click();
      await page.getByText("Position 3 of 4", { exact: true }).waitFor();
      const verified = review.getByRole("button", { name: "Correct fork · Nd4+", exact: true });
      await verified.click();
      await page.getByText("Position 2 of 2", { exact: true }).waitFor();
      assert.equal(await verified.getAttribute("aria-pressed"), "true");
      assert(requests.some(url => replayRead(url)
        && url.searchParams.get("dataset") === refreshedDataset));

      // Simulate dataset replacement while the browser cannot load fresh context.
      await page.route("**/api/context", route => route.fulfill({ status: 503, json: { error: "Context unavailable" } }));
      const changed = page.waitForResponse(response =>
        new URL(response.url()).pathname === "/api/games/forks" && response.status() === 409);
      sql(db, "UPDATE metadata SET dataset='replacement-fixture'");
      assert.equal((await (await changed).json()).code, "game_dataset_changed");
      await page.getByText("Context unavailable", { exact: false }).waitFor();
      assert.equal(await page.getByRole("region", { name: "Review fork" }).count(), 0);
      await page.unroute("**/api/context");
      await page.getByRole("button", { name: "Retry", exact: true }).click();
      await list.getByText("1 fork move · 1 game", { exact: true }).waitFor();
      assert(requests.some(url => url.pathname === "/api/games/forks" &&
        url.searchParams.get("dataset") === "replacement-fixture"));
      assert(firstForkRead() >= 0);
      assert.equal(requests.slice(firstForkRead()).filter(url => url.pathname === "/api/games").length, 0);
      console.log("Mounted verified-only fork filters, replay, qualification refresh, and dataset cleanup passed.");
    } finally {
      await page.close();
    }
  });
}

async function betterCaptureFlow(browser) {
  const db = path.join(root, "captures.sqlite3");
  const page = await browser.newPage({ viewport: { width: 1280, height: 860 } });
  page.setDefaultTimeout(10000);
  const fen = "8/ppK2k2/5pb1/5n2/6P1/2P5/PP1B4/4R3 w - - 5 31";
  const pgn = '[White "Learner"]\n[Black "Capture fixture"]\n[SetUp "1"]\n' +
    '[FEN "' + fen + '"]\n\n31. Kxb7 Nh4 1/2-1/2';
  try {
    await serve(candidate, db, async ({ origin, api }) => {
      await importGame(api, db, "Learner", pgn);
      await importGame(api, db, "WhiteFeedback", whitePgn);
      await drained(db);
      await addLine(api, "Capture review book", "white", ["c7b7", "a7a5", "b7a7"], { fen });

      const requests = [];
      page.on("request", request => requests.push(new URL(request.url())));
      await enterGames(page, origin);
      const openGame = () => chooseGame(page, /Learner vs Capture fixture/);
      await openGame();
      const summary = page.getByText("Better captures", { exact: true });
      const better = page.getByRole("region", { name: "Better captures" });
      const captures = better.getByRole("table", { name: "Better captures" });
      const entry = captures.getByRole("button", { name: "Review 31. Kxb7 → gxf5", exact: true });
      const alternate = better.getByRole("button", { name: "Better capture · gxf5", exact: true });
      const author = page.getByRole("button", { name: "Add line from board position", exact: true });
      const feedbackAuthor = panel(page).getByRole("button", { name: "Add line for Nh4", exact: true });
      const captureRead = url => url.pathname.endsWith("/better-captures");
      await summary.waitFor();
      assert.equal(requests.filter(captureRead).length, 0);
      await page.route(captureRead, route => route.fulfill({
        status: 503, json: { code: "view_unavailable", error: "Better captures unavailable." },
      }), { times: 1 });
      await summary.click();
      await better.getByText("Better captures unavailable.", { exact: false }).waitFor();
      assert.equal(await author.isEnabled(), true);
      await better.getByRole("button", { name: "Retry better captures" }).click();
      await better.getByText("No better captures found in completed fork checks.").waitFor();
      assert.equal(await qualifyFork(db, ["g4f5", "c7b8", "c7b7"]), "best_outside_candidates");
      const dataset = (await api("context")).dataset;
      const forks = await api("games/forks?" + new URLSearchParams({ dataset }));
      assert.equal(forks.moves, 0);
      assert.equal(sql(db, "SELECT count(*) FROM tactics WHERE game_id=" +
        "(SELECT id FROM games WHERE black='Capture fixture')"), "0");

      await entry.waitFor();
      const reads = requests.filter(captureRead).length;
      await captures.getByRole("button", { name: "Played", exact: true }).click();
      assert.equal(requests.filter(captureRead).length, reads);
      await entry.click();
      await page.getByText("Position 0 of 2", { exact: true }).waitFor();
      await feedbackAuthor.waitFor();
      await alternate.click();
      await page.getByText("Position 1 of 1", { exact: true }).waitFor();
      assert.equal(await author.isDisabled(), true);
      assert.equal(await feedbackAuthor.count(), 0);
      await better.getByRole("button", { name: "Played continuation · Kxb7", exact: true }).click();
      await page.getByText("Position 1 of 2", { exact: true }).waitFor();
      assert.equal(await author.isEnabled(), true);
      await feedbackAuthor.waitFor();

      await page.getByRole("button", { name: "Next move", exact: true }).click();
      await page.getByText("Position 2 of 2", { exact: true }).waitFor();
      await summary.click();
      await page.locator('section[aria-label="Better captures"]').waitFor({ state: "detached" });
      await page.getByText("Position 2 of 2", { exact: true }).waitFor();
      assert.equal(await author.isEnabled(), true);

      await summary.click();
      await entry.click();
      await alternate.click();
      await page.getByText("Position 1 of 1", { exact: true }).waitFor();
      await summary.click();
      await page.locator('section[aria-label="Better captures"]').waitFor({ state: "detached" });
      await page.getByText("Position 0 of 2", { exact: true }).waitFor();
      assert.equal(await author.isEnabled(), true);

      // A reply from the prior selected game must not attach to the replacement.
      let release;
      const gate = new Promise(resolve => { release = resolve; });
      const waiting = page.waitForRequest(request => captureRead(new URL(request.url())));
      await page.route(captureRead, async route => {
        const reply = await route.fetch();
        await gate;
        await route.fulfill({ response: reply }).catch(() => {});
      }, { times: 1 });
      await summary.click();
      await waiting;
      await chooseGame(page, /WhiteFeedback vs Guest/);
      await page.getByText("Position 0 of 6", { exact: true }).waitFor();
      release();
      assert.equal(await better.count(), 0);
      await openGame();

      await summary.click();
      await entry.click();
      await alternate.click();
      sql(db, "UPDATE metadata SET dataset='changed-capture-fixture'");
      await better.getByText("The game archive changed.", { exact: false }).waitFor();
      await page.getByText("Position 0 of 2", { exact: true }).waitFor();
      assert.equal(await author.isEnabled(), true);
      assert.equal(await entry.count(), 0);
      console.log("Mounted pictured better capture, branch authoring, late reply, and same-game dataset replacement passed.");
    });
  } finally {
    await page.close();
  }
}

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.TEMPO_QUALIFY_CHROME });
  try {
    if (forkReviewOnly) {
      await forkReviewFlow(browser);
      await betterCaptureFlow(browser);
    }
    else if (!comparisonOnly) await openingReviewFlow(browser);
    if (!openingReviewOnly && !forkReviewOnly) await fixtureFlow(browser);
    if (predecessor) await predecessorFlow(browser);
  } finally {
    await browser.close();
    fs.rmSync(root, { recursive: true, force: true });
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
