// Build ui first. This mounts its production entry point with controlled HTTP replies.
// Usage: node tools/qualify_study_feedback.cjs [--browser-path CHROMIUM] [--dist UI_DIST] [--case NAME]
const assert = require("node:assert/strict");
const { readFile } = require("node:fs/promises");
const path = require("node:path");
const { chromium } = require("playwright-core");
const { Chess } = require("../ui/node_modules/chess.js");

const options = {};
for (let i = 2; i < process.argv.length; i += 2) {
  assert.ok(["--browser-path", "--dist", "--case"].includes(process.argv[i]) && process.argv[i + 1],
    "Expected --browser-path CHROMIUM, --dist UI_DIST, or --case NAME");
  options[process.argv[i]] = process.argv[i + 1];
}
const dist = path.resolve(options["--dist"] ?? path.join(__dirname, "../ui/dist"));
const origin = "http://tempo.test";
const dataset = "shared-study-feedback";
const mime = { ".html": "text/html", ".js": "text/javascript", ".css": "text/css", ".svg": "image/svg+xml", ".mp3": "audio/mpeg" };
const button = (page, name) => page.getByRole("button", { name, exact: true });
const status = (page, text) => page.getByRole("status").filter({ hasText: new RegExp(`^${text}$`) });
const roles = { p: "pawn", n: "knight", b: "bishop", r: "rook", q: "queen", k: "king" };
// Piece placement from the reported screenshot; its clocks/rights are not shown.
const nb4 = { fen: "rk5r/p4R1p/1pp1B3/8/8/8/PbN3PP/7K w - - 0 1", moves: ["c2b4"] };
const longer = { fen: new Chess().fen(), moves: ["e2e4", "e7e5", "g1f3", "b8c6", "f1b5"] };

function play(game, movement) {
  return game.move({ from: movement.slice(0, 2), to: movement.slice(2, 4), promotion: movement[4] });
}
function position(route, step = route.moves.length) {
  const game = new Chess(route.fen);
  for (const movement of route.moves.slice(0, step)) play(game, movement);
  return game;
}
const legal = fen => new Chess(fen).moves({ verbose: true }).map(move => move.lan);
function puzzle(route, step = 0, rating = null, mode = "study") {
  const fen = position(route, step).fen();
  return {
    dataset, play: 11, puzzle: "feedback-puzzle", mode, color: new Chess(route.fen).turn() === "w" ? "white" : "black",
    step, fen, legal: rating ? [] : legal(fen), last_move: step ? route.moves[step - 1] : null,
    result: rating ? { rating, repeat: rating === "Again" ? { Placed: 18 } : "None", due_day: "2026-12-04" } : null,
    solution: rating ? route : null,
  };
}
function studyPuzzle(view, route = nb4) {
  return { dataset, attempt: 7, kind: "tactic", activity_mode: "full_line", title: "Feedback puzzle",
    color: view.color, fen: route.fen, legal: legal(route.fen), result: null, puzzle: view };
}
function single(result = null) {
  return { dataset, attempt: 7, kind: "tactic", activity_mode: "single_answer", title: "Feedback tactic",
    color: "white", fen: nb4.fen, legal: legal(nb4.fen), result };
}
const singleResult = () => ({ rating: "Again", answers: ["c2b4"], display_move: "c2b4", repeat_after: 18 });
const moveIntent = (step = 0, played = null) => ({ dataset, play: 11, step, played });
const nextIntent = { dataset, after: 7 };

async function boardMatches(page, game) {
  const pieces = game.board().flat().filter(Boolean).map(piece =>
    [piece.square, `${piece.color === "w" ? "white" : "black"} ${roles[piece.type]}`]).sort();
  await page.waitForFunction(expected => {
    const actual = [...document.querySelectorAll("cg-board piece:not(.fading)")]
      .map(piece => [piece.cgKey, piece.cgPiece]).sort();
    return JSON.stringify(actual) === JSON.stringify(expected);
  }, pieces);
}
async function arrowShows(page, movement) {
  const arrow = page.locator('svg.cg-shapes line[stroke="#4f8a59"]');
  await arrow.waitFor({ state: "attached" });
  const hashes = await arrow.evaluateAll(lines => lines.map(line => line.closest("g[cgHash]").getAttribute("cgHash")));
  assert.equal(hashes.length, 1);
  assert.ok(hashes[0].includes(`,${movement.slice(0, 2)},${movement.slice(2, 4)},green`), hashes[0]);
}
async function noRetiredControls(page) {
  for (const label of ["Show solution", "Back to result", "Reveal solution", "Reveal move", "First position", "Previous move", "Next move", "Last position", "Review move", "Review after answer", "Review after line", "View source game", "Repeat this line", "Skip to your move"]) {
    assert.equal(await button(page, label).count(), 0, `Retired exercise control: ${label}`);
  }
  assert.equal(await page.getByText(/^(Repeat after \d+ cards|Repeat saved for Study|First Study review .+|Position \d+ of \d+)$/).count(), 0);
}
async function feedback(page, route, step, rating = "Again", finalBoard) {
  await status(page, rating).waitFor();
  const game = position(route, step);
  const movement = play(game, route.moves[step]);
  await page.getByText(`Answer: ${movement.san}`, { exact: true }).waitFor();
  await boardMatches(page, finalBoard ?? game);
  await arrowShows(page, route.moves[step]);
  await noRetiredControls(page);
}
async function move(page, movement, color = "white") {
  const board = page.locator("cg-board");
  await board.scrollIntoViewIfNeeded();
  const box = await board.boundingBox();
  const touch = await page.evaluate(() => navigator.maxTouchPoints > 0);
  for (const square of [movement.slice(0, 2), movement.slice(2, 4)]) {
    const file = square.charCodeAt(0) - 97;
    const rank = Number(square[1]) - 1;
    const x = box.x + (color === "white" ? file + .5 : 7.5 - file) * box.width / 8;
    const y = box.y + (color === "white" ? 7.5 - rank : rank + .5) * box.height / 8;
    if (touch) await page.touchscreen.tap(x, y);
    else await page.mouse.click(x, y);
  }
  if (movement.length === 5) await button(page, { q: "Queen", r: "Rook", n: "Knight", b: "Bishop" }[movement[4]]).click();
}

async function mounted(browser, surface, fixture, test) {
  const context = await browser.newContext(surface.mobile
    ? { viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true }
    : { viewport: { width: 1280, height: 900 } });
  const page = await context.newPage();
  page.setDefaultTimeout(5000);
  const writes = [], reads = [], faults = [], unexpected = [];
  await page.addInitScript(session => {
    localStorage.setItem("tempo-v2-board-sounds", "false");
    if (session) sessionStorage.setItem("tempo.tactic-pack-session", JSON.stringify(session));
  }, fixture.session ?? null);
  page.on("pageerror", error => faults.push(error.message));
  await page.route(origin + "/**", async route => {
    const request = route.request();
    const { pathname } = new URL(request.url());
    if (!pathname.startsWith("/api/")) {
      const file = pathname === "/" ? (surface.mobile ? "private.html" : "index.html") : pathname.slice(1);
      return route.fulfill({ contentType: mime[path.extname(file)], body: await readFile(path.join(dist, file)) });
    }
    if (request.method() === "POST") {
      const intent = request.postDataJSON();
      writes.push([pathname, intent]);
      const handler = fixture.posts?.[pathname];
      if (handler) return handler(route, intent);
    } else {
      reads.push(pathname);
      if (pathname === "/api/study/game-departure" && fixture.card?.activity_mode === "opening_line")
        return fixture.departure ? fixture.departure(route) : route.fulfill({ body: "null", contentType: "application/json" });
      if (pathname === "/api/study") return route.fulfill({ json: fixture.card });
      if (pathname === "/api/study/counts") return route.fulfill({ json: {
        dataset, day: "2026-12-01", new: 0, reviews: 1, preparing: false, opening_order: "standard",
      } });
      if (pathname === "/api/settings/opening-playback") return route.fulfill({ json: { delay_ms: 100 } });
      if (pathname === "/api/tactics/capture-context") return route.fulfill({ json: { dataset } });
      if (pathname === "/api/tactics/packs") return route.fulfill({ json: { dataset, revision: "feedback-v1", themes: [] } });
      if (pathname === "/api/tactics/plays/11" && fixture.pack) return route.fulfill({ json: fixture.pack });
      if (pathname === "/api/tactics/plays") return route.fulfill({ json: [] });
    }
    unexpected.push([request.method(), pathname]);
    return route.fulfill({ status: 500, json: { error: "Unexpected qualification request" } });
  });
  try {
    await page.goto(origin);
    await test({ page, writes, reads });
    assert.deepEqual(unexpected, []);
    assert.equal(reads.some(path => /^\/api\/study\/\d+\/(context|opponent-move)$/.test(path) ||
      path.startsWith("/api/openings/study-review")), false, "Study must not read optional Games or engine context");
    assert.deepEqual(faults, []);
  } finally {
    await context.close();
  }
}

const cases = [
  ["resumed_nb4", async (browser, surface) => {
    // The original screenshot fails here on the baseline: it leaves the knight
    // on c2 and hides the answer behind its optional solution viewer.
    await mounted(browser, surface, { card: studyPuzzle(puzzle(nb4, 0, "Again")) }, async ({ page, writes }) => {
      await feedback(page, nb4, 0);
      await button(page, "Next card").waitFor();
      await page.reload();
      await feedback(page, nb4, 0);
      assert.deepEqual(writes, [], "Rendering or resuming a correction must not submit it");
    });
  }],
  ["single_answer", async (browser, surface) => {
    await mounted(browser, surface, { card: single(singleResult()) }, async ({ page, writes }) => {
      await feedback(page, nb4, 0);
      await button(page, "Next card").waitFor();
      assert.deepEqual(writes, []);
    });
  }],
  ...[false, true].map(reveal => [`first_${reveal ? "reveal" : "miss"}`, async (browser, surface) => {
    const fixture = { card: studyPuzzle(puzzle(nb4)), posts: {} };
    fixture.posts["/api/study/puzzle-move"] = (route, intent) => {
      assert.deepEqual(intent, moveIntent(0, reveal ? null : "c2a3"));
      const accepted = { ...puzzle(nb4, 0, "Again"), before_fen: nb4.fen };
      fixture.card = studyPuzzle(accepted);
      return route.fulfill({ json: accepted });
    };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await button(page, "Reveal answer").waitFor();
      if (reveal) await button(page, "Reveal answer").click();
      else await move(page, "c2a3");
      await feedback(page, nb4, 0);
      assert.deepEqual(writes, [["/api/study/puzzle-move", moveIntent(0, reveal ? null : "c2a3")]]);
    });
  }]),
  ...[false, true].map(reveal => [`later_${reveal ? "reveal" : "miss"}`, async (browser, surface) => {
    const fixture = { card: studyPuzzle(puzzle(longer), longer), posts: {} };
    fixture.posts["/api/study/puzzle-move"] = (route, intent) => {
      const accepted = intent.step === 0
        ? { ...puzzle(longer, 2), before_fen: longer.fen }
        : { ...puzzle(longer, 2, "Again"), before_fen: position(longer, 2).fen() };
      fixture.card = studyPuzzle(accepted, longer);
      return route.fulfill({ json: accepted });
    };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await button(page, "Reveal answer").waitFor();
      await move(page, "e2e4");
      await boardMatches(page, position(longer, 2));
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      if (reveal) await button(page, "Reveal answer").click();
      else await move(page, "b1c3");
      await feedback(page, longer, 2);
      assert.deepEqual(writes, [
        ["/api/study/puzzle-move", moveIntent(0, "e2e4")],
        ["/api/study/puzzle-move", moveIntent(2, reveal ? null : "b1c3")],
      ]);
    });
  }]),
  ["malformed_puzzle_retry", async (browser, surface) => {
    let deliveries = 0;
    const accepted = { ...puzzle(nb4, 0, "Again"), before_fen: nb4.fen };
    const fixture = { card: studyPuzzle(puzzle(nb4)), posts: {
      "/api/study/puzzle-move": (route, intent) => {
        assert.deepEqual(intent, moveIntent());
        return route.fulfill({ json: ++deliveries === 1
          ? { ...accepted, solution: { ...nb4, moves: [] } } : accepted });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes, reads }) => {
      await button(page, "Reveal answer").click();
      await button(page, "Retry").waitFor();
      await boardMatches(page, new Chess(nb4.fen));
      assert.equal(await status(page, "Again").count(), 0);
      assert.equal(await page.getByText("Answer: Nb4", { exact: true }).count(), 0);
      await noRetiredControls(page);
      assert.equal(reads.filter(read => read === "/api/study").length, 1, "Malformed receipts cannot fall back to Current");
      await button(page, "Retry").click();
      await feedback(page, nb4, 0);
      assert.deepEqual(writes, Array.from({ length: 2 }, () => ["/api/study/puzzle-move", moveIntent()]));
    });
  }],
  ["lost_response_recovery", async (browser, surface) => {
    let deliveries = 0;
    const accepted = { ...puzzle(nb4, 0, "Again"), before_fen: nb4.fen };
    const fixture = { card: studyPuzzle(puzzle(nb4)), posts: {} };
    fixture.posts["/api/study/puzzle-move"] = (route, intent) => {
      assert.deepEqual(intent, moveIntent());
      fixture.card = studyPuzzle(accepted);
      return ++deliveries === 1 ? route.abort() : route.fulfill({ json: accepted });
    };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await button(page, "Reveal answer").click();
      await button(page, "Retry").waitFor();
      await boardMatches(page, new Chess(nb4.fen));
      await page.reload();
      await feedback(page, nb4, 0);
      await page.reload();
      await feedback(page, nb4, 0);
      assert.deepEqual(writes, Array.from({ length: 2 }, () => ["/api/study/puzzle-move", moveIntent()]));
    });
  }],
  ["good_with_opponent_reply", async (browser, surface) => {
    const route = { fen: longer.fen, moves: longer.moves.slice(0, 2) };
    const fixture = { card: studyPuzzle(puzzle(route), route), posts: {} };
    let nextDeliveries = 0;
    fixture.posts["/api/study/puzzle-move"] = (request, intent) => {
      assert.deepEqual(intent, moveIntent(0, "e2e4"));
      const accepted = { ...puzzle(route, 2, "Good"), before_fen: route.fen };
      fixture.card = studyPuzzle(accepted, route);
      return request.fulfill({ json: accepted });
    };
    fixture.posts["/api/study/next"] = request => ++nextDeliveries === 1
      ? request.abort() : request.fulfill({ json: null });
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await button(page, "Reveal answer").waitFor();
      await move(page, "e2e4");
      await button(page, "Retry next card").waitFor();
      await feedback(page, route, 0, "Good", position(route));
      assert.equal(await button(page, "Next card").count(), 0, "Correct Study results continue automatically");
      await button(page, "Retry next card").click();
      await button(page, "Check deck").waitFor();
      assert.deepEqual(writes, [["/api/study/puzzle-move", moveIntent(0, "e2e4")],
        ["/api/study/next", nextIntent], ["/api/study/next", nextIntent]]);
    });
  }],
  ["alternate_mating_promotion", async (browser, surface) => {
    const route = { fen: "7k/P7/6K1/8/8/8/8/8 w - - 0 1", moves: ["a7a8r"] };
    assert.ok(position(route).isCheckmate());
    const fixture = { card: studyPuzzle(puzzle(route), route), posts: {
      "/api/study/puzzle-move": (request, intent) => {
        assert.deepEqual(intent, moveIntent(0, "a7a8r"));
        return request.fulfill({ json: { ...puzzle(route, 1, "Good"), before_fen: route.fen } });
      },
      "/api/study/next": request => request.abort(),
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await button(page, "Reveal answer").waitFor();
      await move(page, "a7a8r");
      await button(page, "Retry next card").waitFor();
      await feedback(page, route, 0, "Good");
      assert.deepEqual(writes, [["/api/study/puzzle-move", moveIntent(0, "a7a8r")],
        ["/api/study/next", nextIntent]]);
    });
  }],
  ["missing_display_move", async (browser, surface) => {
    let deliveries = 0;
    const fixture = { card: single(), posts: {
      "/api/study/answer": request => {
        const result = singleResult();
        if (++deliveries === 1) delete result.display_move;
        return request.fulfill({ json: result });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes, reads }) => {
      await button(page, "Reveal answer").click();
      await button(page, "Retry").waitFor();
      await boardMatches(page, new Chess(nb4.fen));
      assert.equal(await status(page, "Again").count(), 0);
      assert.equal(await page.getByText("Answer: Nb4", { exact: true }).count(), 0);
      assert.equal(reads.filter(read => read === "/api/study").length, 1);
      await button(page, "Retry").click();
      await feedback(page, nb4, 0);
      assert.equal(writes.length, 2);
      assert.equal(writes[0][0], "/api/study/answer");
      assert.equal(writes[0][1].played, null);
      assert.deepEqual(writes[0], writes[1]);
    });
  }],
  ["tactics_feedback", async (browser, surface) => {
    const fixture = { card: single(singleResult()), pack: puzzle(nb4, 0, null, "first"),
      session: { dataset, play: 11, revision: "feedback-v1", theme: "mix", band: null }, posts: {
        "/api/tactics/plays/move": (request, intent) => {
          assert.deepEqual(intent, moveIntent());
          return request.fulfill({ json: { ...puzzle(nb4, 0, "Again", "first"), before_fen: nb4.fen } });
        },
      } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await button(page, "Tactics").click();
      await button(page, "Reveal answer").click();
      await feedback(page, nb4, 0);
      assert.deepEqual(writes, [["/api/tactics/plays/move", moveIntent()]]);
    });
  }],
  ...["Good", null].map(rating => [`opening_return_to_route_${rating ?? "ungraded"}`, async (browser, surface) => {
    const card = { dataset, attempt: 7, kind: "opening", activity_mode: "opening_line",
      color: "white", fen: nb4.fen, legal: legal(nb4.fen), result: null,
      opening: { run: 7, revision: 1, phase: "correction", index: 0, prompts: 2,
        role: null, guide: "c2b4", assessment: rating ? 23 : null,
        feedback: { before: nb4.fen, correct: true, moves: [], shown: "c2b4", rating } } };
    await mounted(browser, surface, { card }, async ({ page, writes }) => {
      await status(page, rating ?? "Accepted reply").waitFor();
      await page.getByText("Play the saved move to continue.", { exact: true }).waitFor();
      await page.getByText("Play Nb4", { exact: true }).waitFor();
      await arrowShows(page, "c2b4");
      await button(page, "Play shown move").waitFor();
      await noRetiredControls(page);
      assert.deepEqual(writes, []);
    });
  }]),
  ["reject_direct_opening", async (browser, surface) => {
    const card = { ...single(), kind: "opening", lead_in: longer, introduction_move: "c2b4" };
    await mounted(browser, surface, { card }, async ({ page, writes }) => {
      await page.getByRole("alert").filter({ hasText: "The Study reply was incomplete. Retry." }).waitFor();
      assert.equal(await page.locator("cg-board").count(), 0);
      assert.equal(await button(page, "Reveal answer").count(), 0);
      await noRetiredControls(page);
      assert.deepEqual(writes, [], "An invalid opening cannot fall back to ordinary Study");
    });
  }],
  ["settle_retired_receipt", async (browser, surface) => {
    const intent = { dataset, run: 41, revision: 2, action: { kind: "repeat" } };
    const fixture = { card: single(singleResult()), posts: {
      "/api/study/opening-line": (route, received) => {
        assert.deepEqual(received, intent);
        return route.fulfill({ json: { ...intent, view: { retired: "deliberately not renderable" } } });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await feedback(page, nb4, 0);
      await page.evaluate(intent => new Promise((resolve, reject) => {
        const request = indexedDB.open("tempo-study-answer-journal", 1);
        request.onerror = () => reject(request.error);
        request.onsuccess = () => {
          const db = request.result;
          const tx = db.transaction("metadata", "readwrite");
          tx.objectStore("metadata").put({ intent, issued: { retired: true } },
            ["opening-line-v1", intent.dataset, intent.run, intent.revision, intent.action.kind, ""]);
          tx.oncomplete = () => { db.close(); resolve(); };
          tx.onabort = () => reject(tx.error);
        };
      }), intent);
      await page.reload();
      await feedback(page, nb4, 0);
      assert.deepEqual(writes, [["/api/study/opening-line", intent]]);
      await page.reload();
      await feedback(page, nb4, 0);
      assert.equal(writes.length, 1, "A settled retired command cannot be re-delivered or rendered");
    });
  }],
  ["black_departure_same_destination", async (browser, surface) => {
    const fen = "4k3/8/8/1r2r3/8/8/8/K7 b - - 0 1";
    const card = { dataset, attempt: 7, kind: "opening", activity_mode: "opening_line", title: "Rooks",
      color: "black", fen, legal: legal(fen), result: null,
      opening: { run: 7, revision: 0, phase: "prompt", index: 0, prompts: 1,
        role: "teach", guide: "b5d5", assessment: null, feedback: null } };
    let reads = 0;
    await mounted(browser, surface, { card, departure: route => ++reads === 1
      ? route.fulfill({ json: { day: "2026-11-24", movement: "e5d5" } })
      : route.fulfill({ status: 503, json: { error: "Unavailable" } }) }, async ({ page, writes }) => {
      await page.getByText("Play Rbd5", { exact: true }).waitFor();
      const note = page.getByText("On November 24, 2026, you played Red5 here.");
      await note.waitFor();
      for (const [shape, element] of [["b5,d5,yellow","line"], ["e5,d5,red","line"], ["d5,red","circle"]])
        await page.locator(`svg.cg-shapes g[cgHash*="${shape}"] ${element}`).waitFor({ state: "attached" });
      await note.waitFor({ state: "hidden", timeout: 8000 });
      await page.getByText("Play Rbd5", { exact: true }).waitFor();
      assert.deepEqual(writes, []);
    });
  }],
  ["opening_guided_correction", async (browser, surface) => {
    const card = { dataset, attempt: 7, kind: "opening", activity_mode: "opening_line", title: "Opening",
      color: "white", fen: nb4.fen, legal: legal(nb4.fen), result: null,
      opening: { run: 7, revision: 0, phase: "prompt", index: 0, prompts: 1,
        role: "scheduled", assessment: null, feedback: null } };
    const corrected = { ...card, opening: { ...card.opening, revision: 1, phase: "correction", role: null,
      guide: "c2b4", assessment: 23,
      feedback: { before: nb4.fen, correct: false, moves: [], shown: "c2b4", rating: "Again" } } };
    let cueReads = 0;
    await mounted(browser, surface, { card, departure: route => {
      cueReads++;
      assert.equal(new URL(route.request().url()).searchParams.get("revision"), "1");
      return route.fulfill({ json: { day: "2026-11-24", movement: "c2e3" } });
    }, posts: {
      "/api/study/opening-line": (route, intent) => route.fulfill({ json: { ...intent, view: corrected } }),
    } }, async ({ page, writes }) => {
      await button(page, "Reveal answer").waitFor();
      assert.equal(cueReads, 0);
      await button(page, "Reveal answer").click();
      await page.getByText("On November 24, 2026, you played Ne3 here.").waitFor();
      await page.locator('svg.cg-shapes g[cgHash*="c2,e3,red"] line').waitFor({ state: "attached" });
      await page.locator('svg.cg-shapes g[cgHash*="e3,red"] circle').waitFor({ state: "attached" });
      await status(page, "Again").waitFor();
      await page.getByText("Play Nb4", { exact: true }).waitFor();
      await arrowShows(page, "c2b4");
      await button(page, "Play shown move").waitFor();
      await boardMatches(page, new Chess(nb4.fen));
      await noRetiredControls(page);
      assert.deepEqual(writes, [["/api/study/opening-line", { dataset, run: 7, revision: 0, action: { kind: "reveal" } }]]);
    });
  }],
];

(async () => {
  const browser = await chromium.launch({ executablePath: options["--browser-path"] });
  let passed = 0;
  try {
    const selected = cases.filter(([name]) => !options["--case"] || name === options["--case"]);
    assert.ok(selected.length, "Unknown --case");
    for (const surface of [{ name: "desktop", mobile: false }, { name: "private-mobile", mobile: true }]) {
      for (const [name, run] of selected) {
        await run(browser, surface);
        passed += 1;
        console.log(`PASS ${surface.name}: ${name}`);
      }
    }
  } finally {
    await browser.close();
  }
  console.log(`${passed} mounted feedback journeys passed in Chromium using the built production client.`);
})().catch(error => { console.error(error); process.exitCode = 1; });
