// Run through opening_line::tests::mounted_desktop_and_private_opening_lines.
const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const { statSync } = require("node:fs");
const { join } = require("node:path");
const { once } = require("node:events");
const { createServer, request } = require("node:http");
const { chromium, webkit } = require("playwright-core");
const { Chess } = require("../ui/node_modules/chess.js");

const [upstream, database, mode, scenario, title, settingsOrigin] = process.argv.slice(2);
const phone = mode === "private";
const button = (page, name) => page.getByRole("button", { name, exact: true });
const path = "**/api/study/opening-line";
const nextPath = "**/api/study/next";
const sql = (query) => Number(execFileSync("sqlite3", [
  "-readonly", database, query,
], { encoding: "utf8" }));
const assessed = () => sql("SELECT count(*) FROM opening_line_assessment");
const nextDay = () => sql("SELECT count(*) FROM opening_next_study_day");
const attempts = () => sql("SELECT count(*) FROM attempts");
const action = request => request.postDataJSON().action.kind;
const waitForAction = (page, kind) => page.waitForResponse(response =>
  response.url().endsWith("/api/study/opening-line") && action(response.request()) === kind);
const noProgress = async page => {
  assert.equal(await page.getByText(/Move \d+ of \d+|reviews? remaining in this line/).count(), 0);
};
const noCompletionControls = async page => {
  await noProgress(page);
  assert.equal(await page.getByText(/^(Line|Practice) complete$/).count(), 0);
  assert.equal(await button(page, "Repeat this line").count(), 0);
  assert.equal(await button(page, "Next card").count(), 0);
};
const setBackgrounded = (page, hidden) => page.evaluate(hidden => {
  if (hidden) Object.defineProperty(document, "hidden", { configurable: true, value: true });
  else delete document.hidden;
  document.dispatchEvent(new Event("visibilitychange"));
}, hidden);

async function proxy() {
  const host = "lean.example.ts.net:10000";
  const server = createServer((req, res) => {
    const headers = { ...req.headers, host, "x-forwarded-host": host,
      "x-forwarded-proto": "https", "tailscale-user-login": "owner@example.com" };
    if (req.headers.origin === "http://" + req.headers.host) headers.origin = "https://" + host;
    const relay = request(upstream + req.url, { method: req.method, headers }, reply => {
      res.writeHead(reply.statusCode, reply.headers);
      reply.pipe(res);
    });
    relay.on("error", error => res.destroy(error));
    req.pipe(relay);
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return { server, url: "http://127.0.0.1:" + server.address().port };
}

async function move(page, uci, color = "white") {
  const board = page.locator("cg-board");
  await board.scrollIntoViewIfNeeded();
  const box = await board.boundingBox();
  for (const square of [uci.slice(0, 2), uci.slice(2, 4)]) {
    const file = square.charCodeAt(0) - 97;
    const rank = Number(square[1]);
    const x = box.x + (color === "black" ? 7.5 - file : file + .5) * box.width / 8;
    const y = box.y + (color === "black" ? rank - .5 : 8.5 - rank) * box.height / 8;
    if (phone) await page.touchscreen.tap(x, y);
    else await page.mouse.click(x, y);
  }
}

function pieceAt(page, square, piece) {
  return page.waitForFunction(([square, piece]) =>
    [...document.querySelectorAll("cg-board piece")]
      .some(element => element.cgKey === square && element.cgPiece === piece), [square, piece]);
}

async function alternateStopsAtTarget(page, base) {
  await page.goto(base);
  await button(page, "Reveal answer").waitFor();
  const issued = await page.evaluate(() => fetch("/api/study").then(response => response.json()));
  assert.equal(issued.opening.prompts, 1);
  assert.equal(issued.opening.full_route, undefined);
  const originalBoard = await page.locator("cg-board").elementHandle();
  let original;
  await page.route(path, async route => {
    original = route.request().postDataJSON();
    assert.equal((await route.fetch()).status(), 200);
    await route.abort();
  }, { times: 1 });
  await move(page, "d2d4");
  await button(page, "Retry").waitFor();
  assert.equal(assessed(), 1);
  await setBackgrounded(page, true);
  const recovered = waitForAction(page, "play");
  const retry = button(page, "Retry");
  await (phone ? retry.tap() : retry.click());
  const replay = await recovered;
  assert.deepEqual(replay.request().postDataJSON(), original);
  const complete = (await replay.json()).view.opening;
  assert.equal(complete.phase, "complete");
  assert.equal(complete.feedback.rating, "Good");
  assert.equal(complete.feedback.return_to_route, undefined);
  assert.deepEqual(complete.feedback.moves, ["d2d4"]);
  await pieceAt(page, "d4", "white pawn");
  assert.ok(await page.evaluate(board => board === document.querySelector("cg-board"), originalBoard));
  assert.equal(assessed(), 1);
  assert.equal(nextDay(), 0);
  assert.equal(sql("SELECT count(*) FROM opening_route_completion"), 0);
  await originalBoard.dispose();
  await page.reload();
  await page.getByText("No cards are ready in today’s queue.", { exact: true }).waitFor();
  assert.equal(assessed(), 1);
}

async function retainedFullRouteStops(page, base) {
  const commands = [];
  page.on("request", request => {
    if (request.url().endsWith("/api/study/opening-line")) commands.push(request.postDataJSON());
  });
  const start = page.waitForResponse(response => response.url().endsWith("/api/study") && response.ok());
  await page.goto(base);
  const issued = await (await start).json();
  assert.equal(issued.opening.full_route, true);
  assert.equal(issued.opening.prompts, 3);
  await button(page, "Reveal answer").waitFor();

  let lost;
  await page.route(path, async route => {
    if (action(route.request()) !== "advance") return route.continue();
    const response = await route.fetch();
    assert.equal(response.status(), 200);
    lost = await response.json();
    await route.abort();
  });
  const play = waitForAction(page, "play");
  await move(page, "e2e4");
  const accepted = (await (await play).json()).view;
  assert.equal(accepted.opening.phase, "accepted");
  assert.equal(accepted.opening.feedback.rating, "Good");
  assert.deepEqual(accepted.opening.feedback.moves, ["e2e4", "e7e5"]);
  const retry = button(page, "Retry");
  await retry.waitFor();
  assert.equal(lost.view.opening.phase, "changed");
  assert.equal(lost.view.opening.full_route, true);
  assert.equal(lost.view.opening.prompts, issued.opening.prompts);
  assert.equal(lost.view.opening.index, issued.opening.index);
  assert.equal(lost.view.fen, accepted.fen);
  assert.equal(assessed(), 1);
  assert.equal(sql("SELECT count(*) FROM opening_review_claim"), 0);
  assert.equal(sql("SELECT count(*) FROM opening_line_receipt"), 2);

  await page.unroute(path);
  const recovery = waitForAction(page, "advance");
  await (phone ? retry.tap() : retry.click());
  assert.deepEqual(await (await recovery).json(), lost);
  assert.deepEqual(commands.map(command => command.action.kind), ["play", "advance", "advance"]);
  assert.deepEqual(commands[2], commands[1]);
  await page.getByText("Opening work changed. Return to Study to continue.", { exact: true }).waitFor();
  await pieceAt(page, "e4", "white pawn");
  await pieceAt(page, "e5", "black pawn");
  assert.equal(await button(page, "Reveal answer").count(), 0);
  assert.equal(sql("SELECT count(*) FROM opening_line_receipt"), 2);
  const next = button(page, "Next card");
  await (phone ? next.tap() : next.click());
  await page.getByText("No cards are ready in today’s queue.", { exact: true }).waitFor();
  assert.deepEqual(commands.map(command => command.action.kind), ["play", "advance", "advance", "leave"]);
  assert.equal(assessed(), 1);
  assert.equal(sql("SELECT count(*) FROM opening_route_completion"), 0);
}

async function branchPlaythrough(page, base) {
  const commands = [];
  page.on("request", request => {
    if (request.url().endsWith("/api/study/opening-line")) commands.push(request.postDataJSON().action);
  });
  const next = page.waitForResponse(response => response.url().endsWith("/api/study/next"));
  await page.goto(base);
  const response = await next.catch(async error => {
    console.error(mode, scenario, await page.locator("body").innerText());
    throw error;
  });
  assert.equal(response.status(), 200, await response.text());
  const issued = await response.json();
  assert.equal(issued.opening.index, 0);
  assert.equal(issued.opening.role, "replay");
  assert.equal(issued.opening.full_route, undefined);
  await pieceAt(page, "f6", "black knight");
  await page.getByText("Recall · a miss schedules a review", { exact: true }).waitFor();
  assert.deepEqual(commands.filter(command => command.kind === "play"), []);
  const transposition = waitForAction(page, "advance");
  const replayed = waitForAction(page, "replay");
  const review = page.waitForResponse(async response =>
    response.url().endsWith("/api/study/opening-line") && action(response.request()) === "advance" &&
    (await response.json()).view.opening.role === "scheduled");
  await move(page, "g1f3");
  assert.equal((await (await transposition).json()).view.opening.role, "replay");
  assert.deepEqual((await (await replayed).json()).view.opening.feedback.moves, ["c2c4", "c7c6"]);
  assert.equal((await (await review).json()).view.opening.role, "scheduled");
  await page.getByText("Scheduled review", { exact: true }).waitFor();
  const finish = waitForAction(page, "play");
  await move(page, "b1c3");
  assert.equal((await (await finish).json()).view.opening.phase, "complete");
  assert.deepEqual(commands.filter(command => command.kind === "play").map(command => command.movement),
    ["g1f3", "b1c3"]);
  assert.equal(commands.filter(command => command.kind === "replay").length, 2);
  assert.equal(assessed(), 4);
  assert.equal(sql("SELECT count(*) FROM opening_route_completion"), 0);
}

async function italianBranches(page, base, twoKnightsFirst) {
  const piano = { square: "c5", piece: "black bishop", answer: "c2c3" };
  const knights = { square: "f6", piece: "black knight", answer: "d2d3" };
  const [firstBranch, secondBranch] = twoKnightsFirst ? [knights, piano] : [piano, knights];
  const commands = [];
  page.on("request", request => {
    if (request.url().endsWith("/api/study/opening-line")) commands.push(request.postDataJSON().action);
  });
  const first = page.waitForResponse(response => response.url().endsWith("/api/study/next"));
  await page.goto(base);
  const issued = await (await first).json();
  assert.equal(issued.opening.index, 0);
  assert.equal(issued.opening.prompts, 4);
  assert.equal(issued.opening.role, "recall");
  assert.equal(issued.opening.full_route, undefined);
  assert.equal(sql("SELECT count(*) FROM learning"), 5);

  for (const [index, movement] of ["e2e4", "g1f3", "f1c4"].entries()) {
    await page.getByText("Recall · a miss schedules a review", { exact: true }).waitFor();
    const accepted = waitForAction(page, "play");
    const advanced = waitForAction(page, "advance");
    await move(page, movement);
    const result = (await (await accepted).json()).view.opening;
    assert.equal(result.feedback.rating, null);
    assert.equal(result.phase, "accepted");
    assert.equal((await (await advanced).json()).view.opening.index, index + 1);
  }
  await pieceAt(page, firstBranch.square, firstBranch.piece);
  await page.getByText("Scheduled review", { exact: true }).waitFor();
  assert.equal(assessed(), 0);
  const second = page.waitForResponse(response => response.url().endsWith("/api/study/next"));
  const firstTarget = waitForAction(page, "play");
  await move(page, firstBranch.answer);
  const completed = (await (await firstTarget).json()).view.opening;
  assert.equal(completed.phase, "complete");
  assert.equal(completed.feedback.rating, "Good");
  assert.deepEqual(completed.feedback.moves, [firstBranch.answer]);

  const next = await (await second).json();
  assert.equal(next.opening.index, 0);
  assert.equal(next.opening.prompts, 4);
  assert.equal(next.opening.role, "replay");
  assert.equal(next.opening.full_route, undefined);
  await pieceAt(page, secondBranch.square, secondBranch.piece);
  await page.getByText("Scheduled review", { exact: true }).waitFor();
  assert.equal(commands.filter(command => command.kind === "play").length, 4);
  assert.equal(commands.filter(command => command.kind === "replay").length, 3);
  assert.equal(assessed(), 1);

  const secondTarget = waitForAction(page, "play");
  await move(page, secondBranch.answer);
  const finished = (await (await secondTarget).json()).view.opening;
  assert.equal(finished.phase, "complete");
  assert.equal(finished.feedback.rating, "Good");
  assert.deepEqual(finished.feedback.moves, [secondBranch.answer]);
  await page.getByText("No cards are ready in today’s queue.", { exact: true }).waitFor();
  assert.deepEqual(commands.filter(command => command.kind === "play").map(command => command.movement),
    ["e2e4", "g1f3", "f1c4", firstBranch.answer, secondBranch.answer]);
  assert.equal(assessed(), 2);
  assert.equal(sql("SELECT count(*) FROM learning"), 5);
  assert.equal(sql("SELECT opening_charged FROM daily_day"), 0);
  assert.equal(sql("SELECT count(*) FROM opening_route_completion"), 0);
}

async function blackBranch(page, base) {
  const commands = [];
  page.on("request", request => {
    if (request.url().endsWith("/api/study/opening-line")) commands.push(request.postDataJSON().action);
  });
  const next = page.waitForResponse(response => response.url().endsWith("/api/study/next"));
  await page.goto(base);
  const response = await next;
  assert.equal(response.status(), 200, await response.text());
  const issued = await response.json();
  assert.equal(issued.color, "black");
  assert.equal(issued.opening.index, 0);
  assert.equal(issued.opening.role, "replay");
  assert.equal(issued.opening.arrival.movement, "e2e4");
  assert.equal(issued.opening.full_route, undefined);
  await pieceAt(page, "c4", "white bishop");
  await pieceAt(page, "e5", "black pawn");
  await page.getByText("Scheduled review", { exact: true }).waitFor();
  assert.deepEqual(commands.filter(command => command.kind === "play"), []);
  const finish = waitForAction(page, "play");
  await move(page, "g8f6", "black");
  assert.equal((await (await finish).json()).view.opening.phase, "complete");
  assert.deepEqual(commands.filter(command => command.kind === "play").map(command => command.movement),
    ["g8f6"]);
  assert.equal(commands.filter(command => command.kind === "replay").length, 1);
  assert.equal(assessed(), 2);
  assert.equal(sql("SELECT count(*) FROM opening_route_completion"), 0);
}

async function openingPlayback(page, base, desktop) {
  const preference = "**/api/settings/opening-playback";
  const fallback = scenario === "playback-fallback";
  const speed = phone ? "very_slow" : "slow";
  const delay = fallback ? 100 : phone ? 750 : 500;
  if (fallback) {
    await page.route(preference, route => route.fulfill({ status: 503, json: { error: "Unavailable" } }));
  } else {
    await desktop.goto(settingsOrigin);
    await button(desktop, "Settings").click();
    const select = desktop.getByLabel("Opening playback speed");
    await desktop.waitForFunction(() => {
      const element = document.querySelector("select:has(option[value=very_slow])");
      return element?.value === "normal" && !element.disabled;
    });
    await select.selectOption(speed);
    await button(desktop, "Save playback speed").click();
    await desktop.getByText("Opening playback speed saved.", { exact: true }).waitFor();
    assert.equal(await select.inputValue(), speed);
    if (desktop !== page) await desktop.close();
  }

  await page.addInitScript(() => {
    const originalFetch = window.fetch.bind(window);
    const trace = window.openingPlaybackTrace = {};
    const opponentVisible = () => [...document.querySelectorAll("cg-board piece")]
      .some(piece => piece.cgKey === "e5" && piece.cgPiece === "black pawn");
    function recordOpponent() {
      if (opponentVisible()) trace.opponent = performance.now() - trace.accepted;
      else requestAnimationFrame(recordOpponent);
    }
    window.fetch = async (url, options) => {
      const command = String(url).endsWith("/api/study/opening-line") ? JSON.parse(options.body) : null;
      if (command?.action.kind === "advance") trace.advance = performance.now() - trace.accepted;
      const response = await originalFetch(url, options);
      if (command?.action.movement === "e2e4") {
        trace.accepted = performance.now();
        requestAnimationFrame(recordOpponent);
      }
      return response;
    };
  });
  const settingsRead = page.waitForResponse(reply => reply.url().endsWith("/api/settings/opening-playback"));
  await page.bringToFront();
  await page.goto(base);
  const reply = await settingsRead;
  if (fallback) assert.equal(reply.status(), 503);
  else assert.deepEqual(await reply.json(), { speed });

  await button(page, "Reveal answer").waitFor();
  const issued = await page.evaluate(() => fetch("/api/study").then(reply => reply.json()));
  const { dataset, opening: { run, revision } } = issued;
  const commands = [];
  page.on("request", request => {
    if (request.url().endsWith("/api/study/opening-line") || request.url().endsWith("/api/study/next")) {
      commands.push(request.postDataJSON());
    }
  });
  const first = waitForAction(page, "play");
  const advance = waitForAction(page, "advance");
  await move(page, "e2e4");
  const accepted = (await (await first).json()).view.opening;
  assert.equal(accepted.feedback.rating, "Good");
  assert.deepEqual(accepted.feedback.moves, ["e2e4", "e7e5"]);
  await advance;
  await page.waitForFunction(() => Number.isFinite(window.openingPlaybackTrace.opponent));
  const trace = await page.evaluate(() => window.openingPlaybackTrace);
  assert.ok(trace.advance >= delay - 25 && trace.opponent >= delay - 25, JSON.stringify({ delay, trace }));
  if (fallback) assert.ok(trace.advance < 450, JSON.stringify(trace));
  const final = waitForAction(page, "play");
  await move(page, "g1f3");
  assert.equal((await (await final).json()).view.opening.feedback.rating, "Good");
  await page.getByText("No cards are ready in today’s queue.", { exact: true }).waitFor();
  assert.deepEqual(commands, [
    { dataset, run, revision, action: { kind: "play", movement: "e2e4" } },
    { dataset, run, revision: revision + 1, action: { kind: "advance" } },
    { dataset, run, revision: revision + 2, action: { kind: "play", movement: "g1f3" } },
    { dataset, run, revision: revision + 3, action: { kind: "leave" } },
    { after: null, dataset },
  ]);
  assert.equal(assessed(), 2);
  assert.equal(sql("SELECT count(*) FROM opening_line_receipt"), 4);
}

async function finalCorrection(page, base) {
  const commands = [];
  const start = page.waitForResponse(response => response.url().endsWith("/api/study") && response.ok());
  const setTitle = view => {
    if (view?.activity_mode !== "opening_line") return;
    if (title) view.title = title;
    else delete view.title;
  };
  await page.route("**/api/study", async route => {
    const response = await route.fetch();
    const view = await response.json();
    setTitle(view);
    await route.fulfill({ response, json: view });
  });
  await page.route(path, async route => {
    const response = await route.fetch();
    const receipt = await response.json();
    setTitle(receipt.view);
    await route.fulfill({ response, json: receipt });
  });
  page.on("request", request => {
    const url = request.url();
    if (url.endsWith("/api/study/opening-line") || url.endsWith("/api/study/next")) {
      commands.push(request.postDataJSON());
    }
  });
  await page.goto(base);
  const issued = await (await start).json();
  const { dataset, opening: { run, revision } } = issued;
  assert.equal(issued.title, title || undefined);
  if (!phone) await button(page, "Review after line").click();
  const reveal = button(page, "Reveal answer");
  await (phone ? reveal.tap() : reveal.click());
  await page.getByText("Play Nf3", { exact: true }).waitFor();
  await noProgress(page);
  assert.equal(assessed(), 2);
  assert.equal(nextDay(), 1);
  const response = waitForAction(page, "play");
  await move(page, "g1f3");
  assert.equal((await (await response).json()).view.opening.phase, "complete");
  if (!phone) {
    await page.getByText("Saved reply Nf3", { exact: true }).waitFor();
    assert.equal(commands.length, 2);
    await button(page, "Close review").click();
  }
  await button(page, "Reveal answer").waitFor();
  assert.deepEqual(commands, [
    { dataset, run, revision, action: { kind: "reveal" } },
    { dataset, run, revision: revision + 1, action: { kind: "play", movement: "g1f3" } },
    { dataset, run, revision: revision + 2, action: { kind: "leave" } },
    { after: null, dataset },
  ]);
  const current = await page.evaluate(() => fetch("/api/study").then(response => response.json()));
  assert.equal(current.kind, "tactic");
  assert.equal(assessed(), 2);
  assert.equal(nextDay(), 1);
}

async function retainedPractice(page) {
  await page.getByText("Play e4", { exact: true }).waitFor();
  await noProgress(page);
  await page.reload();
  await page.getByText("Play e4", { exact: true }).waitFor();
  assert.equal(assessed(), 2);
  let correction;
  await page.route(path, async route => {
    const response = await route.fetch();
    const receipt = await response.json();
    correction = route.request().postDataJSON();
    receipt.view.opening.phase = "complete";
    await route.fulfill({ response, json: receipt });
  }, { times: 1 });
  await move(page, "e2e4");
  const retry = button(page, "Retry");
  await retry.waitFor();
  const exactCorrection = waitForAction(page, "play");
  const progression = waitForAction(page, "advance");
  await retry.click();
  assert.deepEqual((await exactCorrection).request().postDataJSON(), correction);
  assert.equal((await (await progression).json()).view.opening.role, "rehearsal");
  await page.getByText("Practice · ungraded", { exact: true }).waitFor();
  await noProgress(page);
  const next = page.waitForResponse(response => response.url().endsWith("/api/study/next"));
  const accepted = waitForAction(page, "play");
  await move(page, "g1f3");
  assert.equal((await (await accepted).json()).view.opening.phase, "complete");
  assert.equal((await (await next).json()).code, "study_preparing");
  await button(page, "Retry").waitFor();
  await noCompletionControls(page);
  assert.equal(assessed(), 2);
  assert.equal(nextDay(), 0);
  assert.equal(sql("SELECT count(*) FROM opening_line_current"), 0);
}

async function unavailableReview(page) {
  let reviewReads = 0;
  let leaves = 0;
  page.on("request", request => {
    if (request.url().includes("/api/openings/study-review")) reviewReads += 1;
    if (request.url().endsWith("/api/study/opening-line") && action(request) === "leave") leaves += 1;
  });
  const mark = button(page, "Review after line");
  await mark.click();
  const advanced = waitForAction(page, "advance");
  await move(page, "e2e4");
  await advanced;
  await mark.click();
  const finished = waitForAction(page, "play");
  await move(page, "b1c3");
  const { opening } = (await (await finished).json()).view;
  assert.equal(opening.phase, "complete");
  assert.equal(opening.feedback.rating, "Good");
  assert.equal(opening.feedback.review_move, null);
  assert.deepEqual(opening.feedback.moves, ["b1c3"]);
  await page.getByText("Review is unavailable for the marked move.", { exact: true }).waitFor();
  await noCompletionControls(page);
  await page.waitForTimeout(900);
  assert.equal(reviewReads, 0);
  assert.equal(leaves, 0);
  await button(page, "Close review").click();
  await page.getByText("No cards are ready in today’s queue.", { exact: true }).waitFor();
  assert.equal(leaves, 1);
  assert.equal(assessed(), 2);
}

async function leaveTeach(page) {
  await page.getByRole("heading", { name: "Opening line" }).waitFor();
  await page.getByText("Play e4", { exact: true }).waitFor();
  await noProgress(page);
  const leave = waitForAction(page, "leave");
  const next = page.waitForResponse(response => response.url().endsWith("/api/study/next"));
  await button(page, "Leave line").tap();
  assert.equal((await (await leave).json()).view, null);
  const view = await (await next).json();
  assert.equal(view.activity_mode, "single_answer");
  assert.equal(view.introduction_move, "e2e4");
  await page.getByRole("heading", { name: "Play e4" }).waitFor();
  assert.equal(assessed(), 0);
  assert.equal(attempts(), 1);
}

async function teachWhilePreparing(page, base) {
  const advanceCommands = [];
  const playCommands = [];
  const advanceStatuses = [];
  let blockCounts = false;
  let holdCounts;
  let loseReceipt = true;
  await page.route("**/api/study/counts", async route => {
    if (holdCounts) await holdCounts;
    if (blockCounts) return route.fulfill({ status: 503 });
    return route.continue();
  });
  await page.route(path, async route => {
    const command = route.request().postDataJSON();
    if (command.action.kind === "play") playCommands.push(command);
    if (command.action.kind !== "advance") return route.continue();
    advanceCommands.push(command);
    const response = await route.fetch();
    advanceStatuses.push(response.status());
    if (response.ok() && loseReceipt) {
      loseReceipt = false;
      return route.abort();
    }
    await route.fulfill({ response });
  });
  const query = statement => execFileSync("sqlite3", [
    "-cmd", ".timeout 1000", database, statement,
  ], { encoding: "utf8" });
  await page.goto(base);
  await page.getByText("Play e4", { exact: true }).waitFor();
  const totals = page.getByText("2 new · 0 reviews", { exact: true });
  await totals.waitFor();
  const openingHeading = page.getByRole("heading", { name: "Opening line", exact: true });
  if (!phone) {
    await button(page, "Add more").click();
    const submit = button(page, "Add cards");
    await page.waitForFunction(() => Array.from(document.querySelectorAll("button"))
      .some(button => button.textContent === "Add cards" && !button.disabled));
    let releaseCounts;
    holdCounts = new Promise(resolve => { releaseCounts = resolve; });
    try {
      await setBackgrounded(page, true);
      const refresh = page.waitForRequest("**/api/study/counts");
      await setBackgrounded(page, false);
      await refresh;
      assert.equal(await submit.isEnabled(), false);
      assert.equal(await totals.textContent(), "2 new · 0 reviews");
    } finally {
      holdCounts = undefined;
      releaseCounts();
    }
    await page.waitForFunction(() => Array.from(document.querySelectorAll("button"))
      .some(button => button.textContent === "Add cards" && !button.disabled));
    await button(page, "Add more").click();
  }
  const top = (await openingHeading.boundingBox()).y;
  blockCounts = true;
  query("UPDATE daily_day SET openings_version=NULL");
  const acceptedMove = waitForAction(page, "play");
  await move(page, "e2e4");
  const accepted = (await (await acceptedMove).json()).view;
  assert.equal(accepted.opening.phase, "accepted");
  const preparing = page.getByText("Preparing the next opening move…", { exact: true });
  await preparing.waitFor();
  assert.equal(await totals.textContent(), "2 new · 0 reviews");
  assert.equal((await openingHeading.boundingBox()).y, top);
  assert.equal(await page.getByText("Play e4", { exact: true }).count(), 0);
  assert.equal(await page.getByText("Loading next move…", { exact: false }).count(), 0);
  assert.equal(await button(page, "Next card").count(), 0);
  assert.equal(assessed(), 1);
  assert.equal(sql("SELECT opening_charged FROM daily_day"), 1);

  if (phone) {
    await page.reload();
    await preparing.waitFor();
    assert.equal(await page.locator("cg-board").count(), 1);
  } else {
    await setBackgrounded(page, true);
    const attemptsWhileHidden = advanceCommands.length;
    await new Promise(resolve => setTimeout(resolve, 450));
    assert.equal(advanceCommands.length, attemptsWhileHidden);
    await setBackgrounded(page, false);
  }
  blockCounts = false;
  query("UPDATE daily_day SET openings_version=(SELECT openings FROM daily_clock)");
  await page.getByRole("alert").filter({ has: button(page, "Retry") }).waitFor();
  assert.equal(sql("SELECT opening_charged FROM daily_day"), 2);
  const retry = button(page, "Retry");
  await (phone ? retry.tap() : retry.click());
  await page.getByText("Play Nf3", { exact: true }).waitFor();
  const completedMove = waitForAction(page, "play");
  await move(page, "g1f3");
  const completed = (await (await completedMove).json()).view;
  assert.equal(completed.opening.phase, "complete");
  assert.equal(completed.opening.run, accepted.opening.run);
  assert.equal(assessed(), 2);
  assert.equal(sql("SELECT opening_charged FROM daily_day"), 2);
  assert.deepEqual(playCommands.map(command => command.action.movement), ["e2e4", "g1f3"]);
  assert.ok(advanceStatuses.includes(503));
  assert.deepEqual(advanceStatuses.slice(-2), [200, 200]);
  assert.ok(advanceCommands.length >= 3);
  for (const command of advanceCommands) assert.deepEqual(command, {
    dataset: accepted.dataset,
    run: accepted.opening.run,
    revision: accepted.opening.revision,
    action: { kind: "advance" },
  });
}

function leaveJournalMatches({ pending, dataset, handoff = true, settled }) {
  return new Promise((resolve, reject) => {
    const database = indexedDB.open("tempo-study-answer-journal", 1);
    database.onerror = () => reject(database.error);
    database.onsuccess = () => {
      const db = database.result;
      const tx = db.transaction("metadata");
      const keys = tx.objectStore("metadata").getAllKeys();
      tx.onabort = () => { db.close(); reject(tx.error); };
      tx.oncomplete = () => {
        db.close();
        const hasPending = keys.result.some(key => key[0] === "opening-line-v1" && key[4] === "leave");
        const hasHandoff = keys.result.some(key => key[0] === "opening-line-next-v1" && key[1] === dataset);
        const hasSettled = keys.result.some(key => key[0] === "opening-line-settled-v1" && key[1] === dataset);
        resolve(hasPending === pending && (dataset === undefined || hasHandoff === handoff) &&
          (settled === undefined || hasSettled === settled));
      };
    };
  });
}

async function recoverLeave(page, base, scenario) {
  const failDrain = scenario === "recovery-retry";
  const remount = scenario === "recovery-ack-navigation";
  const failAcknowledgement = scenario === "recovery-ack-retry" || remount;
  const leaves = [];
  const nexts = [];
  let currentReads = 0;
  let releaseReplay;
  const resumeReplay = new Promise(resolve => { releaseReplay = resolve; });
  await page.route(path, async route => {
    leaves.push(route.request().postDataJSON());
    const response = await route.fetch();
    assert.equal(response.status(), 200);
    if (leaves.length === 1) return route.abort();
    await resumeReplay;
    await route.fulfill({ response });
  });
  await page.route(nextPath, async route => {
    nexts.push(route.request().postDataJSON());
    await route.continue();
  });
  await page.goto(base);
  await button(page, "Retry").waitFor();
  assert.equal(leaves.length, 1);
  assert.equal(nexts.length, 0);

  page.on("request", request => {
    if (request.url().endsWith("/api/study")) currentReads += 1;
  });
  if (failDrain) {
    await page.addInitScript(() => {
      const getAll = IDBObjectStore.prototype.getAll;
      let failed = false;
      IDBObjectStore.prototype.getAll = function (query, count) {
        if (!failed && this.name === "metadata" && query?.lower?.[0] === "opening-line-v1" && query.lowerOpen) {
          failed = true;
          throw new DOMException("Injected opening journal read failure", "UnknownError");
        }
        return getAll.call(this, query, count);
      };
    });
  }
  if (failAcknowledgement) {
    await page.addInitScript(() => {
      const remove = IDBObjectStore.prototype.delete;
      let failed = false;
      IDBObjectStore.prototype.delete = function (key) {
        const deletion = remove.call(this, key);
        if (!failed && this.name === "metadata" && key[0] === "opening-line-v1" && key[4] === "leave") {
          failed = true;
          this.transaction.abort();
        }
        return deletion;
      };
    });
  }
  const replay = page.waitForRequest(request =>
    request.url().endsWith("/api/study/opening-line") && action(request) === "leave");
  const accepted = waitForAction(page, "leave");
  await page.reload();
  await replay;
  await button(page, "Capture").click();
  await page.getByRole("dialog").waitFor();
  releaseReplay();
  assert.equal((await (await accepted).json()).view, null);
  assert.deepEqual(leaves, [leaves[0], leaves[0]]);
  if (failDrain || failAcknowledgement) {
    await page.getByRole("alert", { includeHidden: true })
      .filter({ hasText: "Study could not access its saved Answers. Retry." }).waitFor({ state: "attached" });
    assert.equal(await page.evaluate(leaveJournalMatches, { pending: failAcknowledgement }), true);
    await button(page, "Close").click();
    if (remount) {
      await button(page, "Tactics").click();
      await page.getByRole("heading", { name: "Study", exact: true }).waitFor({ state: "detached" });
    }
    await setBackgrounded(page, true);
    await button(page, remount ? "Study" : "Retry").click();
    await page.getByText("Loading your deck…", { exact: true }).waitFor();
    await page.waitForFunction(leaveJournalMatches, { pending: false, dataset: leaves[0].dataset });
  } else {
    await page.waitForFunction(leaveJournalMatches, { pending: false });
    assert.equal(nexts.length, 0);
    await page.addInitScript(() => Object.defineProperty(document, "hidden", { configurable: true, value: true }));
    await page.reload();
    await page.getByText("Loading your deck…", { exact: true }).waitFor();
  }
  await page.waitForTimeout(900);
  assert.equal(nexts.length, 0);
  assert.equal(leaves.length, 2);
  assert.equal(currentReads, 0);
  await setBackgrounded(page, false);
  await page.getByText("No cards are ready in today’s queue.", { exact: true }).waitFor();
  assert.deepEqual(nexts, [{ after: null, dataset: leaves[0].dataset }]);
  assert.equal(currentReads, 0);
  assert.equal(assessed(), 2);
  assert.equal(sql("SELECT count(*) FROM opening_line_current"), 0);
}

async function leaveAfterNavigation(page, base, remountInFlight) {
  const leaves = [];
  const nexts = [];
  let currentReads = 0;
  let sendLeave;
  const deliverLeave = new Promise(resolve => { sendLeave = resolve; });
  await page.route(path, async route => {
    leaves.push(route.request().postDataJSON());
    const response = await route.fetch();
    assert.equal(response.status(), 200);
    await deliverLeave;
    await route.fulfill({ response });
  });
  await page.route(nextPath, async route => {
    nexts.push(route.request().postDataJSON());
    await route.continue();
  });
  const inFlight = page.waitForRequest(request =>
    request.url().endsWith("/api/study/opening-line") && action(request) === "leave");
  await page.goto(base);
  const { dataset } = (await inFlight).postDataJSON();
  page.on("request", request => {
    if (request.url().endsWith("/api/study")) currentReads += 1;
  });
  await button(page, "Tactics").click();
  await page.getByRole("heading", { name: "Study", exact: true }).waitFor({ state: "detached" });
  assert.equal(await page.evaluate(leaveJournalMatches, { pending: true }), true);
  await setBackgrounded(page, true);
  if (remountInFlight) {
    await button(page, "Study").click();
    await page.getByText("Loading your deck…", { exact: true }).waitFor();
    await page.waitForTimeout(900);
    assert.equal(leaves.length, 1);
    assert.equal(currentReads, 0);
  }
  const accepted = waitForAction(page, "leave");
  sendLeave();
  assert.equal((await (await accepted).json()).view, null);
  await page.waitForFunction(leaveJournalMatches, { pending: false, dataset });
  assert.equal(nexts.length, 0);
  if (!remountInFlight) await button(page, "Study").click();
  await page.getByText("Loading your deck…", { exact: true }).waitFor();
  await page.waitForTimeout(900);
  assert.equal(leaves.length, 1);
  assert.equal(currentReads, 0);
  assert.equal(nexts.length, 0);
  await setBackgrounded(page, false);
  await page.getByText("No cards are ready in today’s queue.", { exact: true }).waitFor();
  assert.deepEqual(nexts, [{ after: null, dataset }]);
  assert.equal(leaves.length, 1);
  assert.equal(currentReads, 0);
  assert.equal(assessed(), 2);
  assert.equal(sql("SELECT count(*) FROM opening_line_current"), 0);
}

async function holdNextJournalCheck(page) {
  await page.evaluate(() => {
    const reads = new WeakSet();
    const source = IDBObjectStore.prototype.get;
    IDBObjectStore.prototype.get = function (key) {
      if (this.transaction.mode === "readonly" && key[0] === "opening-line-next-v1") reads.add(this.transaction);
      return source.call(this, key);
    };
    const completion = Object.getOwnPropertyDescriptor(IDBTransaction.prototype, "oncomplete");
    Object.defineProperty(IDBTransaction.prototype, "oncomplete", {
      ...completion,
      set(callback) {
        if (typeof callback !== "function") return completion.set.call(this, callback);
        completion.set.call(this, function (event) {
          if (reads.has(this) && !window.releaseNextJournalCheck) {
            window.releaseNextJournalCheck = () => callback.call(this, event);
          } else {
            callback.call(this, event);
          }
        });
      },
    });
  });
}

async function leaveAcrossTabs(page, base, scenario) {
  const queued = scenario === "queued-next-other-tab";
  const displayed = scenario === "stale-complete-other-tab";
  const leaves = [];
  const nexts = [];
  let currentReads = 0;
  let sendLeave;
  const deliverLeave = new Promise(resolve => { sendLeave = resolve; });
  await page.route(path, async route => {
    leaves.push(route.request().postDataJSON());
    if (displayed) return route.continue();
    const response = await route.fetch();
    assert.equal(response.status(), 200);
    await deliverLeave;
    await route.fulfill({ response });
  });
  const recordNext = async route => {
    nexts.push(route.request().postDataJSON());
    await route.continue();
  };
  await page.route(nextPath, recordNext);
  let dataset;
  if (displayed) {
    await page.addInitScript(() => Object.defineProperty(document, "hidden", { configurable: true, value: true }));
    const current = page.waitForResponse(response => response.url().endsWith("/api/study") && response.ok());
    await page.goto(base);
    const view = await (await current).json();
    assert.equal(view.opening.phase, "complete");
    dataset = view.dataset;
    await page.getByRole("heading", { name: "Opening line", exact: true }).waitFor();
  } else {
    const inFlight = page.waitForRequest(request =>
      request.url().endsWith("/api/study/opening-line") && action(request) === "leave");
    await page.goto(base);
    ({ dataset } = (await inFlight).postDataJSON());
  }
  if (queued) {
    await button(page, "Capture").click();
    await page.getByRole("dialog").waitFor();
    sendLeave();
    await page.waitForFunction(leaveJournalMatches, { pending: false, dataset });
    await holdNextJournalCheck(page);
    await button(page, "Close").click();
    await page.waitForFunction(() => Boolean(window.releaseNextJournalCheck));
    await button(page, "Capture").click();
    await page.getByRole("dialog").waitFor();
    await page.evaluate(() => window.releaseNextJournalCheck());
    await page.waitForTimeout(300);
    assert.equal(nexts.length, 0);
  }
  const countCurrent = request => { if (request.url().endsWith("/api/study")) currentReads += 1; };
  page.on("request", countCurrent);
  const other = await page.context().newPage();
  try {
    other.on("request", countCurrent);
    await other.route(nextPath, recordNext);
    await other.route(path, async route => {
      leaves.push(route.request().postDataJSON());
      await route.continue();
    });
    await other.bringToFront();
    await other.goto(base);
    await button(other, "Check deck").waitFor();
    const closed = { pending: false, dataset, handoff: false, settled: true };
    assert.equal(await other.evaluate(leaveJournalMatches, closed), true);
    await page.bringToFront();
    if (queued) await button(page, "Close").click();
    else if (displayed) await setBackgrounded(page, false);
    else {
      const accepted = waitForAction(page, "leave");
      sendLeave();
      assert.equal((await (await accepted).json()).view, null);
    }
    await button(page, "Check deck").waitFor();
    assert.equal(await page.evaluate(leaveJournalMatches, closed), true);
    assert.deepEqual(leaves, queued || displayed ? [leaves[0]] : [leaves[0], leaves[0]]);
    assert.deepEqual(nexts, [{ after: null, dataset }]);
    assert.equal(currentReads, displayed ? 1 : 0);
    assert.equal(assessed(), 2);
    assert.equal(sql("SELECT count(*) FROM opening_line_current"), 0);
  } finally {
    await other.close();
  }
}

const launchDesktop = () => chromium.launch({ executablePath: process.env.TEMPO_QUALIFY_CHROME });

async function journey(base) {
  const browser = await (phone ? webkit.launch() : launchDesktop());
  try {
    const context = await browser.newContext({ viewport: phone ? {width:390,height:844} : {width:1200,height:900},
      hasTouch: phone, isMobile: phone });
    const page = await context.newPage();
    const errors = [];
    page.on("pageerror", error => errors.push(error.message));
    if (scenario !== "line") {
      if (scenario === "playback" || scenario === "playback-fallback") {
        if (phone && scenario === "playback") {
          const desktopBrowser = await launchDesktop();
          try {
            await openingPlayback(page, base, await desktopBrowser.newPage());
          } finally {
            await desktopBrowser.close();
          }
        } else {
          await openingPlayback(page, base, page);
        }
      } else if (scenario === "correction") await finalCorrection(page, base);
      else if (scenario === "alternate-tail") await alternateStopsAtTarget(page, base);
      else if (scenario === "branch") await branchPlaythrough(page, base);
      else if (scenario === "italian-branches" || scenario === "italian-branches-reversed") {
        await italianBranches(page, base, scenario === "italian-branches-reversed");
      }
      else if (scenario === "legacy-stop") await retainedFullRouteStops(page, base);
      else if (scenario === "black-branch") await blackBranch(page, base);
      else if (["recovered", "recovery-retry", "recovery-ack-retry", "recovery-ack-navigation"].includes(scenario)) {
        await recoverLeave(page, base, scenario);
      } else if (["leave-navigation", "leave-in-flight-remount"].includes(scenario)) {
        await leaveAfterNavigation(page, base, scenario === "leave-in-flight-remount");
      } else if (["leave-other-tab", "queued-next-other-tab", "stale-complete-other-tab"].includes(scenario)) {
        await leaveAcrossTabs(page, base, scenario);
      } else if (scenario === "teach-preparing") {
        await teachWhilePreparing(page, base);
      } else {
        await page.goto(base);
        if (scenario === "practice") await retainedPractice(page);
        if (scenario === "unavailable") await unavailableReview(page);
        if (scenario === "teach") await leaveTeach(page);
      }
      assert.deepEqual(errors, []);
      console.log(`${mode}: ${scenario} handoff${title ? ` (${title})` : ""}`);
      return;
    }
    if (!phone) {
      const sizes = Object.fromEntries(["move-self", "move-opponent"].map(cue => [
        statSync(join(__dirname, "../ui/dist/assets/", cue + ".mp3")).size, cue,
      ]));
      await page.addInitScript(sizes => {
        const events = [];
        window.openingCueTrace = events;
        window.AudioContext = class {
          state = "running";
          destination = {};
          decodeAudioData(bytes) { return Promise.resolve({ cue: sizes[bytes.byteLength] }); }
          createGain() { return { gain: {}, connect() {}, disconnect() {} }; }
          createBufferSource() {
            const voice = {
              connect(node) { return node; },
              disconnect() {},
              stop() {},
              start() { events.push(voice.buffer.cue); },
            };
            return voice;
          }
        };
        const fetch = window.fetch.bind(window);
        window.fetch = (url, options) => {
          if (String(url).includes("/api/study/opening-line") && options?.body &&
              JSON.parse(options.body).action?.kind === "advance") events.push("advance");
          return fetch(url, options);
        };
      }, sizes);
    }
    const playable = async () => {
      await page.waitForFunction(() => Array.from(document.querySelectorAll("button"))
        .some(button => button.textContent === "Reveal answer" && !button.disabled));
      await noProgress(page);
      assert.equal(await button(page, "Leave line").count(), 1);
    };
    const waitFor = kind => waitForAction(page, kind);
    const press = locator => phone ? locator.tap() : locator.click();
    const retry = button(page, "Retry");
    await page.goto(base);
    try { await playable(); }
    catch (error) { console.error(mode, await page.locator("body").innerText(), errors); throw error; }
    assert.equal(await button(page, "Review after line").count(), 0);
    const originalBoard = await page.locator("cg-board").elementHandle();
    let dropped;
    let lostAdvance;
    let corruptAdvance;
    let leaveCount = 0;
    let lostLeave;
    let lostNext;
    let nextCount = 0;
    let nextAttempt;
    page.on("request", request => {
      if (request.url().endsWith("/api/study/opening-line") && action(request) === "leave") leaveCount += 1;
    });
    await page.route(path, async route => {
      if (action(route.request()) === "play" && !dropped) {
        dropped = route.request().postDataJSON();
        if (!phone) assert.equal((await route.fetch()).status(), 200);
        return route.abort();
      }
      if (action(route.request()) === "advance" && !lostAdvance) {
        lostAdvance = route.request().postDataJSON();
        return route.abort();
      }
      if (action(route.request()) === "advance" && !phone && !corruptAdvance) {
        corruptAdvance = route.request().postDataJSON();
        const result = await route.fetch();
        const corrupted = await result.json();
        const start = new Chess();
        corrupted.view.fen = start.fen();
        corrupted.view.legal = start.moves({verbose:true}).map(movement => movement.lan);
        return route.fulfill({response:result, json:corrupted});
      }
      if (!phone && action(route.request()) === "leave" && !lostLeave) {
        lostLeave = route.request().postDataJSON();
        assert.equal((await route.fetch()).status(), 200);
        return route.abort();
      }
      await route.continue();
    });
    await page.route(nextPath, async route => {
      nextCount += 1;
      if (phone || lostNext) return route.continue();
      lostNext = route.request().postDataJSON();
      const response = await route.fetch();
      assert.equal(response.status(), 200);
      nextAttempt = (await response.json()).attempt;
      await route.abort();
    });
    await move(page, "e2e4");
    await retry.waitFor();
    const delivery = waitFor("play");
    await press(retry);
    assert.deepEqual((await delivery).request().postDataJSON(), dropped);
    await retry.waitFor();
    await page.getByText("Recall · a miss schedules a review", { exact: true }).waitFor();
    const progression = waitFor("advance");
    await press(retry);
    assert.deepEqual((await progression).request().postDataJSON(), lostAdvance);
    if (!phone) {
      await retry.waitFor();
      const exact = waitFor("advance");
      await press(retry);
      assert.deepEqual((await exact).request().postDataJSON(), corruptAdvance);
    }
    await playable();
    if (!phone) {
      const trace = await page.evaluate(() => window.openingCueTrace);
      assert.ok(trace.indexOf("move-opponent") >= 0 && trace.indexOf("move-opponent") < trace.indexOf("advance"),
        JSON.stringify(trace));
    }

    for (const [index, move_] of ["g1f3", "f1b5", "b5a4", "e1g1", "f1e1"].entries()) {
      if (index === 0 && !phone) {
        await press(button(page, "Review after line"));
        let committed;
        await page.route(path, async route => {
          const result = await route.fetch();
          const corrupted = await result.json();
          committed = route.request().postDataJSON();
          corrupted.view.opening.assessment = null;
          corrupted.view.opening.feedback.rating = null;
          corrupted.view.opening.feedback.repeat = null;
          corrupted.view.opening.feedback.review_move = null;
          await route.fulfill({ response: result, json: corrupted });
        }, { times: 1 });
        await move(page, move_);
        await retry.waitFor();
        assert.equal(assessed(), 1);
        await page.route(path, async route => {
          const result = await route.fetch();
          const corrupted = await result.json();
          const line = corrupted.view.opening;
          line.phase = "complete";
          line.prompts = line.index + 1;
          line.feedback.review_move = "a2a3";
          await route.fulfill({ response: result, json: corrupted });
        }, { times: 1 });
        let exact = waitFor("play");
        await press(retry);
        assert.deepEqual((await exact).request().postDataJSON(), committed);
        await retry.waitFor();
        await page.route(path, async route => {
          const result = await route.fetch();
          const corrupted = await result.json();
          corrupted.view.opening.reviews_remaining += 1;
          await route.fulfill({ response: result, json: corrupted });
        }, { times: 1 });
        exact = waitFor("play");
        await press(retry);
        assert.deepEqual((await exact).request().postDataJSON(), committed);
        await retry.waitFor();
        exact = waitFor("play");
        await press(retry);
        assert.deepEqual((await exact).request().postDataJSON(), committed);
        assert.equal(assessed(), 1);
        await playable();
        continue;
      }
      if (index === 2 && !phone) {
        let committed;
        await page.route(path, async route => {
          const result = await route.fetch();
          const corrupted = await result.json();
          committed = route.request().postDataJSON();
          assert.equal(corrupted.view.opening.feedback.rating, "Again");
          delete corrupted.view.opening.feedback.repeat;
          await route.fulfill({ response: result, json: corrupted });
        }, { times: 1 });
        await move(page, "b5c4");
        await retry.waitFor();
        assert.equal(assessed(), 2);
        const exact = waitFor("play");
        await press(retry);
        assert.deepEqual((await exact).request().postDataJSON(), committed);
        await page.getByText("Play Ba4", { exact: true }).waitFor();
        await move(page, "b5a4");
        await playable();
        continue;
      }
      let revealFinalReply;
      if (phone && index === 4) {
        const ready = new Promise(resolve => { revealFinalReply = resolve; });
        await page.route(path, async route => {
          const response = await route.fetch();
          await ready;
          await route.fulfill({ response });
        }, { times: 1 });
      }
      const response = waitFor("play");
      await move(page, move_);
      if (revealFinalReply) {
        await press(button(page, "Capture"));
        await page.getByRole("dialog").waitFor();
        revealFinalReply();
      }
      const accepted = (await (await response).json()).view.opening;
      assert.equal(accepted.feedback.rating, index % 2 === 0 ? "Good" : null);
      if (index < 4) {
        await playable();
      } else {
        assert.equal(accepted.phase, "complete");
        await noCompletionControls(page);
      }
    }
    assert.equal(assessed(), 3);

    if (!phone) {
      await page.getByText("Saved reply Nf3", { exact: true }).waitFor();
      await page.waitForTimeout(900);
      assert.equal(leaveCount, 0);
      assert.equal(nextCount, 0);
      assert.equal(nextDay(), 1);
      await press(button(page, "Close review"));
      await retry.waitFor();
      assert.equal(leaveCount, 1);
      assert.equal(nextCount, 0);
      const leave = waitFor("leave");
      await press(retry);
      assert.deepEqual((await leave).request().postDataJSON(), lostLeave);
      await retry.waitFor();
      assert.equal(nextCount, 1);
      const issuedCount = attempts();
      const next = page.waitForResponse(response => response.url().endsWith("/api/study/next") && response.ok());
      await press(retry);
      const retriedNext = await next;
      assert.deepEqual(retriedNext.request().postDataJSON(), lostNext);
      assert.equal((await retriedNext.json()).attempt, nextAttempt);
      await button(page, "Reveal answer").waitFor();
      assert.equal(leaveCount, 2);
      assert.equal(nextCount, 2);
      assert.equal(attempts(), issuedCount);
      assert.equal(nextDay(), 1);
    } else {
      const box = await page.locator("cg-board").boundingBox();
      assert.ok(box.x + box.width <= 390);
      await page.waitForTimeout(900);
      assert.equal(leaveCount, 0);
      assert.ok(await page.evaluate(board => board === document.querySelector("cg-board"), originalBoard));
      await setBackgrounded(page, true);
      await press(button(page, "Close"));
      await page.waitForTimeout(900);
      assert.equal(leaveCount, 0);
      await press(button(page, "Tactics"));
      await setBackgrounded(page, false);
      await page.waitForTimeout(900);
      assert.equal(leaveCount, 0);
      assert.equal(nextCount, 0);
      let releaseLeave;
      const resumeLeave = new Promise(resolve => { releaseLeave = resolve; });
      await page.route(path, async route => {
        if (action(route.request()) !== "leave") return route.fallback();
        const response = await route.fetch();
        await resumeLeave;
        await route.fulfill({ response });
      });
      const leaving = page.waitForRequest(request =>
        request.url().endsWith("/api/study/opening-line") && action(request) === "leave");
      const acceptedLeave = waitFor("leave");
      await press(button(page, "Study"));
      await leaving;
      await press(button(page, "Capture"));
      await page.getByRole("dialog").waitFor();
      releaseLeave();
      assert.equal((await (await acceptedLeave).json()).view, null);
      await page.getByText("Loading your deck…", { exact: true }).waitFor({ state: "attached" });
      await page.waitForTimeout(900);
      assert.equal(nextCount, 0);
      await setBackgrounded(page, true);
      await press(button(page, "Close"));
      await page.waitForTimeout(900);
      assert.equal(nextCount, 0);
      await setBackgrounded(page, false);
      await page.getByText("No cards are ready in today’s queue.", { exact: true }).waitFor();
      assert.equal(leaveCount, 1);
      assert.equal(nextCount, 1);
    }
    assert.equal(assessed(), 3);
    assert.deepEqual(errors, []);
    console.log(`${mode}: continuous board, exact Answer and Advance retries, 3 grades, ${phone
      ? "visibility and navigation guards, automatic empty queue handoff"
      : "marked move review, separate exact Leave and Next retries"}`);
  } finally {
    await browser.close();
  }
}

(async () => {
  const relay = phone ? await proxy() : null;
  try { await journey(relay?.url ?? upstream); }
  finally { relay?.server.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
