// Build ui first. This mounts its production entry point with controlled HTTP replies.
// Usage: node tools/qualify_study_feedback.cjs [--browser-engine chromium|webkit] [--browser-path PATH] [--dist UI_DIST] [--case NAME]
const assert = require("node:assert/strict");
const { readFile } = require("node:fs/promises");
const path = require("node:path");
const { chromium, webkit } = require("playwright-core");
const { Chess } = require("../ui/node_modules/chess.js");

const options = {};
for (let i = 2; i < process.argv.length; i += 2) {
  assert.ok(["--browser-engine", "--browser-path", "--dist", "--case"].includes(process.argv[i]) && process.argv[i + 1],
    "Expected --browser-engine chromium|webkit, --browser-path PATH, --dist UI_DIST, or --case NAME");
  options[process.argv[i]] = process.argv[i + 1];
}
const engine = options["--browser-engine"] ?? "chromium";
assert.ok(["chromium", "webkit"].includes(engine), "Expected Chromium or WebKit");
const browserType = engine === "webkit" ? webkit : chromium;
const dist = path.resolve(options["--dist"] ?? path.join(__dirname, "../ui/dist"));
const origin = "https://tempo.test";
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
async function assertStudyBoardFits(page) {
  const geometry = await page.locator(".study-main").evaluate(study => {
    const boxes = [...study.querySelectorAll("cg-board, coords.ranks, coords.files")]
      .map(element => element.getBoundingClientRect().toJSON());
    const { offsetLeft, offsetTop, width, height } = visualViewport;
    return { boxes, viewport: { left: offsetLeft, top: offsetTop, right: offsetLeft + width, bottom: offsetTop + height },
      panelTop: study.querySelector(".study-panel").getBoundingClientRect().top };
  });
  const { boxes, viewport, panelTop } = geometry;
  assert.equal(boxes.length, 3, "The board has file and rank labels");
  assert.ok(boxes.every(box => box.width > 0 && box.height > 0 &&
    box.left >= viewport.left && box.right <= viewport.right && box.top >= viewport.top &&
    box.bottom <= Math.min(panelTop, viewport.bottom)), JSON.stringify(geometry));
  return boxes;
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
    ? { locale: "en-US", viewport: surface.viewport ?? { width: 390, height: 844 }, isMobile: true, hasTouch: true }
    : { locale: "en-US", viewport: { width: 1280, height: 900 } });
  const page = await context.newPage();
  page.setDefaultTimeout(5000);
  const writes = [], reads = [], faults = [], unexpected = [];
  await page.addInitScript(({ session, glideMs }) => {
    localStorage.setItem("tempo-v2-board-sounds", "false");
    if (session) sessionStorage.setItem("tempo.tactic-pack-session", JSON.stringify(session));
    if (glideMs) localStorage.setItem("tempo-v2-piece-glide-ms", String(glideMs));
  }, { session: fixture.session ?? null, glideMs: fixture.glideMs });
  page.on("pageerror", error => faults.push(error.message));
  await context.route(origin + "/**", async route => {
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
      if (fixture.gets?.[pathname]) return fixture.gets[pathname](route);
      if (pathname === "/api/study/game-departure" && fixture.card?.activity_mode === "opening_line")
        return fixture.departure ? fixture.departure(route) : route.fulfill({ body: "null", contentType: "application/json" });
      if (pathname === "/api/study") return fixture.current ? fixture.current(route) : route.fulfill({ json: fixture.card });
      if (pathname === "/api/study/opening-label") {
        const address = new URL(request.url()).searchParams;
        assert.equal(address.get("dataset"), fixture.card?.dataset ?? dataset);
        return fixture.openingLabel ? fixture.openingLabel(route, Number(address.get("run"))) :
          route.fulfill({ json: fixture.card?.opening?.repertoire_label ?? null });
      }
      if (pathname === "/api/study/opening-handoff") {
        return fixture.handoff ? fixture.handoff(route) : route.fulfill({ json: Boolean(fixture.card) });
      }
      if (pathname === "/api/study/counts") return fixture.counts ? fixture.counts(route) : route.fulfill({ json: {
        dataset, day: "2026-12-01", new: 0, reviews: 1, preparing: false, opening_order: "standard",
      } });
      if (pathname === "/api/settings/opening-playback") return route.fulfill({ json: { delay_ms: fixture.delayMs ?? 100 } });
      if (["/api/context", "/api/tactics/capture-context"].includes(pathname)) {
        return route.fulfill({ json: { dataset: fixture.contextDataset ?? dataset } });
      }
      if (pathname === "/api/tactics/packs") return route.fulfill({ json: { dataset, revision: "feedback-v1", themes: [] } });
      if (pathname === "/api/tactics/plays/11" && fixture.pack) return route.fulfill({ json: fixture.pack });
      if (pathname === "/api/tactics/packs/hangingPiece" && fixture.openTactics) return route.fulfill({ json: null });
      if (pathname === "/api/tactics/plays") return route.fulfill({ json: [] });
    }
    unexpected.push([request.method(), pathname]);
    return route.fulfill({ status: 500, json: { error: "Unexpected qualification request" } });
  });
  try {
    await page.goto(origin);
    assert.ok(await page.evaluate(() => window.isSecureContext && typeof crypto.randomUUID === "function"),
      "The mounted origin must support secure-context Web Crypto");
    await test({ page, writes, reads });
    assert.deepEqual(unexpected, []);
    assert.equal(reads.some(path => /^\/api\/study\/\d+\/(context|opponent-move)$/.test(path) ||
      path.startsWith("/api/openings/study-review")), false, "Study must not read optional Games or engine context");
    assert.deepEqual(faults, []);
  } finally {
    await context.close();
  }
}

async function holdNextPackJournalOpen(page, database) {
  await page.evaluate(database => {
    const open = IDBFactory.prototype.open;
    IDBFactory.prototype.open = function(name, ...args) {
      const request = open.call(this, name, ...args);
      if (name === database) {
        IDBFactory.prototype.open = open;
        Object.defineProperty(request, "onsuccess", { set(callback) {
          request.addEventListener("success", () => {
            window.releasePackJournalOpen = () => callback.call(request);
          }, { once: true });
        } });
      }
      return request;
    };
  }, database);
}

function writeStudyJournal(page, store, key, value, database = "tempo-study-answer-journal") {
  return page.evaluate(({ store, key, value, database }) => new Promise((resolve, reject) => {
    const request = indexedDB.open(database, 1);
    request.onupgradeneeded = () => {
      request.result.createObjectStore("pending");
      if (database === "tempo-study-answer-journal") request.result.createObjectStore("metadata");
    };
    request.onerror = () => reject(request.error);
    request.onsuccess = () => {
      const db = request.result;
      const tx = db.transaction(store, "readwrite");
      tx.objectStore(store).put(value, key);
      tx.oncomplete = () => { db.close(); resolve(); };
      tx.onabort = () => reject(tx.error);
    };
  }), { store, key, value, database });
}

async function waitForJournalAcknowledgement(page, store, key, database = "tempo-study-answer-journal") {
  const settled = await page.evaluate(async ({ store, key, database }) => {
    const open = indexedDB.open(database, 1);
    const db = await new Promise((resolve, reject) => {
      open.onsuccess = () => resolve(open.result);
      open.onerror = () => reject(open.error);
    });
    try {
      const deadline = performance.now() + 5000;
      while (performance.now() < deadline) {
        const absent = await new Promise((resolve, reject) => {
          const tx = db.transaction(store);
          const entry = tx.objectStore(store).getKey(key);
          tx.oncomplete = () => resolve(entry.result === undefined);
          tx.onabort = () => reject(tx.error);
        });
        if (absent) return true;
        await new Promise(resolve => setTimeout(resolve, 20));
      }
      return false;
    } finally {
      db.close();
    }
  }, { store, key, database });
  assert.ok(settled, `The exact journal entry remains pending: ${JSON.stringify(key)}`);
}

function studyJournalEntry({ database, store, key }) {
  return new Promise((resolve, reject) => {
    const request = indexedDB.open(database, 1);
    request.onerror = () => reject(request.error);
    request.onsuccess = () => {
      const db = request.result;
      const read = db.transaction(store).objectStore(store).get(key);
      read.onerror = () => { db.close(); reject(read.error); };
      read.onsuccess = () => { db.close(); resolve(read.result); };
    };
  });
}

function readStudyJournal(page, store, key, database = "tempo-study-answer-journal") {
  return page.evaluate(studyJournalEntry, { database, store, key });
}

function openingCard(fen, role = "scheduled") {
  return { dataset, attempt: 7, kind: "opening", activity_mode: "opening_line", title: "Authored line title",
    color: "white", fen, legal: role === "replay" ? [] : legal(fen), result: null,
    opening: { run: 7, repertoire_label: "Test repertoire", revision: 0, phase: "prompt", index: 0, prompts: 2,
      role, assessment: null, feedback: null } };
}

function openingSuccess(card, route) {
  return { ...card, fen: position(route, 2).fen(), legal: [],
    opening: { ...card.opening, revision: 1, phase: "accepted", role: null,
      feedback: { before: route.fen, correct: true, moves: route.moves.slice(0, 2), shown: null, rating: null } } };
}

async function trackOpeningMotion(page, checkViewport = false) {
  await page.evaluate(checkViewport => {
    const board = document.querySelector("cg-board");
    const trace = window.openingMotion = { board, white: [], black: [], visibleFrames: [], unlockedBeforeSettle: false };
    const width = board.getBoundingClientRect().width / 8;
    // Capture synchronous renderer writes too. The erroneous layout-effect
    // ordering can reach the destination and restage within a single frame.
    const record = (piece, style) => {
      const [, x, y] = style?.match(/translate\((-?[\d.]+)px,\s*(-?[\d.]+)px\)/) ?? [];
      if (piece.tagName !== "PIECE" || y === undefined) return;
      const file = Math.round(Number(x) / width);
      const at = performance.now();
      const rank = Number(y) / width;
      if (piece.cgPiece === "black pawn" && file === 2) trace.black.push({ at, rank });
      if (piece.cgPiece === "white pawn" && file === 4) trace.white.push({ at, rank });
    };
    new MutationObserver(records => {
      const targets = new Set();
      for (const { target, oldValue } of records) {
        record(target, oldValue);
        targets.add(target);
      }
      for (const target of targets) record(target, target.getAttribute("style"));
    }).observe(board, { attributes: true, attributeFilter: ["style"], attributeOldValue: true, subtree: true });
    const check = () => {
      const reveal = [...document.querySelectorAll("button")].find(button => button.textContent === "Reveal answer");
      const rank = trace.black.at(-1)?.rank;
      if (reveal && !reveal.disabled && rank > 1.005 && rank < 1.995) trace.unlockedBeforeSettle = true;
      if (checkViewport) {
        const heading = document.querySelector(".opening-repertoire-heading").getBoundingClientRect();
        const pawns = Array.from(board.querySelectorAll("piece"));
        for (const [square, color, low, high] of [["e4", "white", 4, 6], ["c6", "black", 1, 2]]) {
          const pawn = pawns.find(piece => piece.cgKey === square && piece.cgPiece === `${color} pawn`);
          if (!pawn) continue;
          const offset = new DOMMatrix(getComputedStyle(pawn).transform).m42 / width;
          if (offset <= low + .01 || offset >= high - .01) continue;
          const piece = pawn.getBoundingClientRect();
          trace.visibleFrames.push({
            color,
            headingVisible: heading.top >= 0 && heading.bottom <= visualViewport.height,
            pawnVisible: piece.top >= 0 && piece.bottom <= visualViewport.height,
            headingTop: heading.top,
            boardBottom: board.getBoundingClientRect().bottom,
            boardTop: board.getBoundingClientRect().top,
            headingHeight: heading.height,
            panelHeight: document.querySelector(".study-panel").getBoundingClientRect().height,
            viewport: visualViewport.height,
          });
        }
      }
      requestAnimationFrame(check);
    };
    requestAnimationFrame(check);
  }, checkViewport);
}

const unavailableCurrent = route => route.fulfill({
  status: 503, json: { code: "view_unavailable", error: "This view is temporarily unavailable." },
});

const cases = [
  ["settings_confirmation_does_not_shift_layout", async (browser, surface) => {
    const gets = {
      "/api/settings": route => route.fulfill({ json: { chesscom: "", lichess: "" } }),
      "/api/settings/new-openings": route => route.fulfill({ json: { opening_limit: 20, tactic_limit: 20, paused: false, ordering: "standard" } }),
      "/api/settings/book-misses": route => route.fulfill({ json: { dataset, can_enable: true, enabled: false } }),
      "/api/settings/game-sync": route => route.fulfill({ json: { enabled: false } }),
    };
    await mounted(browser, surface, { card: single(), gets }, async ({ page, writes, reads }) => {
      await page.emulateMedia({ reducedMotion: "reduce" });
      await button(page, "Settings").click();
      if (!surface.mobile) await button(page, "Save settings").and(page.locator(":enabled")).waitFor();
      const range = page.getByRole("slider", { name: "Piece glide duration" });
      await range.focus();
      await page.keyboard.press("End");
      const save = button(page, "Save piece glide duration");
      const section = save.locator("xpath=ancestor::section[1]");
      const field = section.getByRole("slider");
      const before = await section.boundingBox();
      // Programmatic submit preserves the slider focus, independent of click focus
      // conventions and the save button becoming disabled after acceptance.
      await section.locator("form").evaluate(form => form.requestSubmit());
      const toast = page.locator(".ui-toast-message");
      await toast.waitFor({ state: "attached", timeout: 800 });
      assert.equal(await toast.locator("..").getAttribute("role"), "status");
      assert.match(await toast.textContent(), /saved/i);
      assert.deepEqual(await section.boundingBox(), before);
      assert.ok(await field.evaluate(element => element === document.activeElement));
      assert.ok(await toast.evaluate(element => {
        const host = element.parentElement;
        const box = element.getBoundingClientRect();
        return getComputedStyle(host).position === "fixed" && getComputedStyle(host).pointerEvents === "none" &&
          getComputedStyle(element).transitionDuration === "0s" && box.left >= 0 &&
          innerWidth - box.right === 16 && innerHeight - box.bottom === 16;
      }));
      const requestCount = reads.length;
      await toast.waitFor({ state: "detached" });
      assert.deepEqual(await section.boundingBox(), before);
      assert.deepEqual(writes, []);
      assert.equal(reads.length, requestCount);
    });
  }],

  ...[false, true].map(persistent => [persistent ? "navbar_current_manual_retry" : "navbar_current_auto_retry", async (browser, surface) => {
    let requests = 0;
    let remainingFailures = 0;
    const card = single();
    const fixture = { card, openTactics: true, current: route => {
      requests += 1;
      if (remainingFailures > 0) {
        remainingFailures -= 1;
        return unavailableCurrent(route);
      }
      return route.fulfill({ json: card });
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      const reveal = button(page, "Reveal answer").and(page.locator(":enabled"));
      await reveal.waitFor();
      await button(page, "Tactics").click();
      remainingFailures = persistent ? 2 : 1;
      const failed = page.waitForResponse(response => response.url().endsWith("/api/study") && response.status() === 503);
      await button(page, "Study").click();
      await failed;
      assert.equal(await page.getByRole("alert").count(), 0);
      if (persistent) {
        await button(page, "Retry").waitFor();
        assert.equal(requests, 3, "The automatic retry has a fixed limit");
        await button(page, "Retry").click();
      }
      await reveal.waitFor();
      await boardMatches(page, new Chess(card.fen));
      assert.equal(requests, persistent ? 4 : 3);
      assert.equal(await button(page, "Retry").count(), 0);
      assert.deepEqual(writes, []);
    });
  }]),
  ...[[503, "service_busy"], [500, "view_unavailable"]].map(([status, code]) =>
    [`navbar_current_manual_retry_for_${status}_${code}`, async (browser, surface) => {
      let requests = 0;
      const fixture = { card: single(), current: route => ++requests === 1
        ? route.fulfill({ status, json: { code, error: "Study request failed" } })
        : route.fulfill({ json: fixture.card }) };
      await mounted(browser, surface, fixture, async ({ page, writes }) => {
        await button(page, "Retry").waitFor();
        assert.equal(requests, 1);
        await button(page, "Retry").click();
        await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
        assert.equal(requests, 2);
        assert.deepEqual(writes, []);
      });
    }]),
  ...["navigation", "visibility"].map(reason => [`navbar_current_cancels_retry_on_${reason}`, async (browser, surface) => {
    let requests = 0;
    const fixture = { card: single(), openTactics: true, current: route =>
      ++requests === 2 ? unavailableCurrent(route) : route.fulfill({ json: fixture.card }) };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      const reveal = button(page, "Reveal answer").and(page.locator(":enabled"));
      await reveal.waitFor();
      await button(page, "Tactics").click();
      const failed = page.waitForResponse(response => response.url().endsWith("/api/study") && response.status() === 503);
      await button(page, "Study").click();
      await failed;
      if (reason === "navigation") {
        await button(page, "Tactics").click();
      } else {
        await page.evaluate(() => {
          Object.defineProperty(document, "hidden", { configurable: true, value: true });
          document.dispatchEvent(new Event("visibilitychange"));
        });
      }
      await page.waitForTimeout(400);
      assert.equal(requests, 2);
      if (reason === "navigation") {
        await button(page, "Study").click();
      } else {
        await page.evaluate(() => {
          delete document.hidden;
          document.dispatchEvent(new Event("visibilitychange"));
        });
      }
      await reveal.waitFor();
      assert.equal(requests, 3);
      assert.deepEqual(writes, []);
    });
  }]),
  ["navbar_current_discards_late_reply", async (browser, surface) => {
    const started = Promise.withResolvers();
    const release = Promise.withResolvers();
    let requests = 0;
    const fixture = { card: single(), openTactics: true, current: async route => {
      if (++requests === 2) {
        started.resolve();
        await release.promise;
        await route.fulfill({ json: single(singleResult()) }).catch(() => {});
      } else {
        await route.fulfill({ json: fixture.card });
      }
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      const reveal = button(page, "Reveal answer").and(page.locator(":enabled"));
      await reveal.waitFor();
      await button(page, "Tactics").click();
      try {
        await button(page, "Study").click();
        await started.promise;
        await button(page, "Tactics").click();
        await button(page, "Study").click();
        await reveal.waitFor();
      } finally {
        release.resolve();
      }
      await reveal.waitFor();
      assert.equal(await status(page, "Again").count(), 0);
      assert.equal(requests, 3);
      assert.deepEqual(writes, []);
    });
  }],

  ...["next", "another_tab"].map(source => [`matching_answer_after_${source}`, async (browser, surface) => {
    const held = Promise.withResolvers();
    const fixture = { card: source === "next" ? null : single(), posts: {
      "/api/study/next": async route => {
        await held.promise;
        fixture.card = single();
        return route.fulfill({ json: fixture.card });
      },
      "/api/study/answer": (route, intent) => {
        assert.deepEqual(intent, { dataset, attempt: 7, played: "c2b4" });
        fixture.card = single(singleResult());
        return route.fulfill({ json: fixture.card.result });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      if (source === "next") await page.waitForFunction(() => [...document.querySelectorAll("button")]
        .some(button => button.textContent === "Check again"));
      else await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      try {
        await writeStudyJournal(page, "pending", [dataset, 7, "c2b4"],
          { version: 1, dataset, attempt: 7, action: { kind: "play", move: "c2b4" } });
      } finally {
        held.resolve();
      }
      if (source === "another_tab") {
        await button(page, "Reveal answer").click();
        await page.getByText("A command for this Study decision is already saved.", { exact: false }).waitFor();
        assert.equal(writes.length, 0, "A competing command must be rejected by journal admission");
        await button(page, "Retry").click();
      }
      await feedback(page, nb4, 0);
      const answer = ["/api/study/answer", { dataset, attempt: 7, played: "c2b4" }];
      assert.deepEqual(writes, source === "next" ? [["/api/study/next", { dataset, after: null }], answer] : [answer]);
    });
  }]),
  ...[
    ["answer", false], ["puzzle", false], ["answer", true], ["puzzle", true],
  ].map(([kind, malformed]) => [
    `predecessor_${kind}_cannot_${malformed ? "block" : "replace"}_a_journaled_decision`, async (browser, surface) => {
    const held = Promise.withResolvers();
    const result = kind === "puzzle" ? puzzle(nb4, 0, "Again") : singleResult();
    const card = kind === "puzzle" ? studyPuzzle(puzzle(nb4)) : single();
    const endpoint = kind === "puzzle" ? "/api/study/puzzle-move" : "/api/study/answer";
    const fixture = { card, current: async route => {
      await held.promise;
      return route.fulfill({ json: fixture.card });
    }, posts: {
      [endpoint]: (route, intent) => {
        if (intent.played !== null) return route.fulfill({ status: 409, json: { code: "answer_conflict" } });
        fixture.card = kind === "puzzle" ? studyPuzzle(result) : single(result);
        return route.fulfill({ json: kind === "puzzle" ? { ...result, before_fen: nb4.fen } : result });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      try {
        if (kind === "answer") {
          await writeStudyJournal(page, "pending", [dataset, 7, "reveal"],
            { version: 1, dataset, attempt: 7, action: { kind: "reveal" } });
          await page.evaluate(data => localStorage.setItem("tempo.pending-answer.v2", JSON.stringify(data)),
            { dataset, attempt: 7, played: malformed ? "invalid" : "c2b4" });
        } else {
          await writeStudyJournal(page, "pending", ["study", dataset, "move", 11, 0, "reveal"],
            { kind: "move", intent: moveIntent() }, "tempo-puzzle-command-journal");
          await page.evaluate(intent => sessionStorage.setItem("tempo.lichess.v1.study", JSON.stringify({ kind: "move", intent })),
            moveIntent(0, malformed ? "invalid" : "c2b4"));
        }
      } finally {
        held.resolve();
      }
      await feedback(page, nb4, 0);
      const expected = [endpoint, kind === "puzzle" ? moveIntent() : { dataset, attempt: 7, played: null }];
      assert.deepEqual(writes[0], expected, "The previously journaled decision must deliver first");
      if (malformed) assert.deepEqual(writes, [expected], "Malformed predecessor data must never be delivered");
    });
  }]),
  ["same_opening_action_keeps_the_retained_envelope", async (browser, surface) => {
    const card = openingCard(new Chess().fen());
    const intent = { dataset, run: card.opening.run, revision: card.opening.revision, action: { kind: "reveal" } };
    const fixture = { card, posts: {
      "/api/study/opening-line": (route, posted) => {
        assert.deepEqual(posted, intent);
        fixture.card = single(singleResult());
        return route.fulfill({ json: { ...intent, view: { historical: true } } });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await writeStudyJournal(page, "metadata", ["opening-line-v1", dataset, intent.run, intent.revision, "reveal", ""],
        { version: 1, intent });
      await button(page, "Reveal answer").click();
      await feedback(page, nb4, 0);
      assert.deepEqual(writes, [["/api/study/opening-line", intent]]);
    });
  }],
  ["next_refreshes_context_after_dataset_change", async (browser, surface) => {
    const replacement = "replacement-dataset";
    const fixture = { card: null, posts: {
      "/api/study/next": (route, intent) => {
        if (intent.dataset === dataset) {
          fixture.contextDataset = replacement;
          return route.fulfill({ status: 409, json: { code: "stale_dataset", error: "Study dataset changed" } });
        }
        assert.equal(intent.dataset, replacement);
        fixture.card = { ...single(), dataset: replacement };
        return route.fulfill({ json: fixture.card });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes, reads }) => {
      await button(page, "Retry").click();
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      assert.deepEqual(writes, [["/api/study/next", { dataset, after: null }],
        ["/api/study/next", { dataset: replacement, after: null }]]);
      assert.equal(reads.filter(path => path === "/api/context").length, 2);
    });
  }],
  ...[
    ["answer", "/api/study/answer", single(), "pending", [dataset, 7, "reveal"]],
    ["puzzle", "/api/study/puzzle-move", studyPuzzle(puzzle(nb4)),
      "pending", ["study", dataset, "move", 11, 0, "reveal"], "tempo-puzzle-command-journal"],
    ["opening", "/api/study/opening-line", openingCard(new Chess().fen()),
      "metadata", ["opening-line-v1", dataset, 7, 0, "reveal", ""]],
  ].map(([kind, endpoint, card, store, entryKey, database]) => [`stale_${kind}_refreshes_an_empty_current`, async (browser, surface) => {
    const replacement = "replacement-dataset";
    const held = Promise.withResolvers();
    const stale = route => route.fulfill({ status: 409, json: { code: "stale_dataset", error: "Study dataset changed" } });
    let issued;
    async function original(route, intent) {
      if (issued) {
        assert.deepEqual(intent, issued);
        return route.fulfill({ status: 409, json: { code: "stale_attempt", error: "This attempt ended" } });
      }
      issued = intent;
      await held.promise;
      fixture.card = null;
      fixture.contextDataset = replacement;
      return stale(route);
    }
    const fixture = { card, posts: {
      [endpoint]: original,
      "/api/study/answer": (route, intent) => {
        if (intent.dataset === replacement) {
          fixture.card = card;
          return stale(route);
        }
        assert.equal(kind, "answer");
        return original(route, intent);
      },
      "/api/study/next": (route, intent) => {
        assert.equal(intent.dataset, replacement);
        fixture.card = { ...single(), dataset: replacement };
        return route.fulfill({ json: fixture.card });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes, reads }) => {
      const first = page.waitForRequest(request => request.url().endsWith(endpoint));
      let envelope;
      try {
        await button(page, "Reveal answer").click();
        await first;
        envelope = await readStudyJournal(page, store, entryKey, database);
        assert.ok(envelope);
      } finally {
        held.resolve();
      }
      await button(page, "Check again").click();
      const reveal = button(page, "Reveal answer").and(page.locator(":enabled"));
      await reveal.waitFor();
      assert.deepEqual(await readStudyJournal(page, store, entryKey, database), envelope);
      const replay = page.waitForResponse(response => response.url().endsWith(endpoint) &&
        response.request().postDataJSON().dataset === dataset && response.status() === 409);
      await reveal.click();
      assert.deepEqual((await replay).request().postDataJSON(), issued);
      await reveal.waitFor();
      assert.deepEqual(writes.map(([route]) => route), [endpoint, "/api/study/next", "/api/study/answer", endpoint]);
      assert.equal(reads.filter(route => route === "/api/context").length, 1);
    });
  }]),
  ["failed_background_answer_leaves_other_receipts_recoverable", async (browser, surface) => {
    const card = openingCard(new Chess().fen());
    const intent = { dataset, run: 7, revision: 0, action: { kind: "reveal" } };
    const current = { ...card, opening: { ...card.opening, revision: 1, phase: "correction",
      role: null, guide: "e2e4", assessment: 22,
      feedback: { before: card.fen, correct: false, moves: [], shown: "e2e4", rating: "Again" } } };
    const answerKey = [dataset, 9, "reveal"];
    const openingKey = ["opening-line-v1", dataset, 7, 0, "reveal", ""];
    const held = Promise.withResolvers();
    let answerCalls = 0;
    const fixture = { card: current, posts: {
      "/api/study/answer": async route => {
        if (++answerCalls === 1) {
          await held.promise;
          return route.fulfill({ status: 503, json: { error: "Delivery unavailable" } });
        }
        return route.fulfill({ status: 409, json: { code: "stale_attempt" } });
      },
      "/api/study/opening-line": (route, posted) => {
        assert.deepEqual(posted, intent);
        return route.fulfill({ json: { ...posted, view: current } });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await button(page, "Play shown move").and(page.locator(":enabled")).waitFor();
      const delivering = page.waitForRequest(request => request.url().endsWith("/api/study/answer"));
      await writeStudyJournal(page, "pending", answerKey,
        { version: 1, dataset, attempt: 9, action: { kind: "reveal" } });
      await page.evaluate(() => window.dispatchEvent(new Event("focus")));
      try {
        await delivering;
        await writeStudyJournal(page, "metadata", openingKey, {
          version: 2, intent,
          issued: { index: 0, phase: "prompt", prompts: card.opening.prompts, role: card.opening.role, fen: card.fen },
        });
        await page.evaluate(() => {
          Object.defineProperty(document, "hidden", { configurable: true, value: true });
          document.dispatchEvent(new Event("visibilitychange"));
        });
      } finally {
        held.resolve();
      }
      const retry = button(page, "Retry saved command");
      await retry.waitFor();
      assert.equal(writes.length, 1, "No new background delivery while hidden");
      await page.evaluate(() => {
        Object.defineProperty(document, "hidden", { configurable: true, value: false });
        document.dispatchEvent(new Event("visibilitychange"));
      });
      await waitForJournalAcknowledgement(page, "metadata", openingKey);
      assert.deepEqual(writes.map(([path]) => path), ["/api/study/answer", "/api/study/opening-line"]);
      await retry.click();
      await waitForJournalAcknowledgement(page, "pending", answerKey);
      await retry.waitFor({ state: "hidden" });
      assert.deepEqual(writes.map(([path]) => path),
        ["/api/study/answer", "/api/study/opening-line", "/api/study/answer"]);
    });
  }],
  ["peer_acknowledgement_clears_the_parked_notice", async (browser, surface) => {
    const key = [dataset, 9, "reveal"];
    const unrelated = [dataset, 10, "reveal"];
    let calls = 0;
    const fixture = { card: single(), posts: {
      "/api/study/answer": (route, posted) => route.fulfill(posted.attempt === 9 && ++calls === 1
        ? { status: 503, json: { error: "Delivery unavailable" } }
        : { status: 409, json: { code: "stale_attempt" } }),
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await writeStudyJournal(page, "pending", key, { version: 1, dataset, attempt: 9, action: { kind: "reveal" } });
      await page.evaluate(() => window.dispatchEvent(new Event("focus")));
      const retry = button(page, "Retry saved command");
      await retry.waitFor();
      const peer = await page.context().newPage();
      try {
        await peer.goto(origin);
        await waitForJournalAcknowledgement(peer, "pending", key);
      } finally {
        await peer.close();
      }

      await writeStudyJournal(page, "pending", unrelated,
        { version: 1, dataset, attempt: 10, action: { kind: "reveal" } });
      await page.evaluate(() => window.dispatchEvent(new Event("focus")));
      await waitForJournalAcknowledgement(page, "pending", unrelated);
      await retry.waitFor({ state: "hidden" });
      assert.deepEqual(writes.map(([, payload]) => payload.attempt), [9, 9, 10]);
    });
  }],
  ["late_failure_cannot_restore_a_peer_acknowledged_notice", async (browser, surface) => {
    const key = [dataset, 9, "reveal"];
    const started = Promise.withResolvers();
    const held = Promise.withResolvers();
    let calls = 0;
    const fixture = { card: single(), posts: {
      "/api/study/answer": async route => {
        if (++calls === 1) {
          started.resolve();
          await held.promise;
          return route.fulfill({ status: 503, json: { error: "Delivery unavailable" } });
        }
        return route.fulfill({ status: 409, json: { code: "stale_attempt" } });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await page.evaluate(key => {
        const get = IDBObjectStore.prototype.getKey;
        IDBObjectStore.prototype.getKey = function (candidate) {
          const request = get.call(this, candidate);
          if (JSON.stringify(candidate) === JSON.stringify(key)) {
            this.transaction.addEventListener("complete", () => { window.peerReconciled = request.result === undefined; });
          }
          return request;
        };
      }, key);
      await writeStudyJournal(page, "pending", key, { version: 1, dataset, attempt: 9, action: { kind: "reveal" } });
      await page.evaluate(() => window.dispatchEvent(new Event("focus")));
      try {
        await started.promise;
        const peer = await page.context().newPage();
        try {
          await peer.goto(origin);
          await waitForJournalAcknowledgement(peer, "pending", key);
        } finally {
          await peer.close();
        }
      } finally {
        held.resolve();
      }
      await page.waitForFunction(() => window.peerReconciled);
      await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
      assert.equal(await button(page, "Retry saved command").count(), 0);
      assert.deepEqual(writes.map(([, payload]) => payload.attempt), [9, 9]);
    });
  }],
  ["bounded_explicit_recovery_retains_remaining_commands", async (browser, surface) => {
    const key = attempt => [dataset, attempt, "reveal"];
    let available = false;
    const fixture = { card: single(), posts: {
      "/api/study/answer": route => route.fulfill(available
        ? { status: 409, json: { code: "stale_attempt" } }
        : { status: 503, json: { error: "Delivery unavailable" } }),
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      for (let attempt = 20; attempt < 29; attempt += 1) {
        await writeStudyJournal(page, "pending", key(attempt),
          { version: 1, dataset, attempt, action: { kind: "reveal" } });
      }
      const ninth = page.waitForResponse(response => response.url().endsWith("/api/study/answer") &&
        response.request().postDataJSON().attempt === 28);
      const handoff = ["opening-line-next-v1", dataset];
      await writeStudyJournal(page, "metadata", handoff, { dataset, run: 15, revision: 4 });
      await page.evaluate(() => window.dispatchEvent(new Event("focus")));
      const retry = button(page, "Retry saved command");
      await retry.waitFor();
      await ninth;
      await waitForJournalAcknowledgement(page, "metadata", handoff);

      available = true;
      await retry.click();
      await waitForJournalAcknowledgement(page, "pending", key(27));
      assert.ok(await retry.isVisible(), "One exact command still needs retry");
      assert.equal(writes.filter(([, payload]) => payload.attempt === 28).length, 1);
      await retry.click();
      await waitForJournalAcknowledgement(page, "pending", key(28));
      await retry.waitFor({ state: "hidden" });
      assert.equal(writes.filter(([, payload]) => payload.attempt === 28).length, 2);
    });
  }],
  ["failed_handoff_cleanup_stays_available_for_explicit_retry", async (browser, surface) => {
    const key = ["opening-line-next-v1", dataset];
    const leave = { dataset, run: 15, revision: 4 };
    const fixture = { card: single(), handoff: route => route.fulfill({ json: true }) };
    await mounted(browser, surface, fixture, async ({ page, reads, writes }) => {
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await page.evaluate(key => {
        const matches = candidate => JSON.stringify(candidate) === JSON.stringify(key);
        const remove = IDBObjectStore.prototype.delete;
        IDBObjectStore.prototype.delete = function (candidate) {
          const request = remove.call(this, candidate);
          if (matches(candidate)) {
            IDBObjectStore.prototype.delete = remove;
            this.transaction.abort();
          }
          return request;
        };
        const get = IDBObjectStore.prototype.get;
        window.handoffChecks = 0;
        IDBObjectStore.prototype.get = function (candidate) {
          const request = get.call(this, candidate);
          if (matches(candidate) && this.transaction.mode === "readonly") {
            this.transaction.addEventListener("complete", () => { window.handoffChecks++; });
          }
          return request;
        };
      }, key);
      await writeStudyJournal(page, "metadata", key, leave);
      await page.evaluate(() => window.dispatchEvent(new Event("focus")));
      const retry = button(page, "Retry saved command");
      await retry.waitFor();
      const checks = await page.evaluate(() => {
        const previous = window.handoffChecks;
        window.dispatchEvent(new Event("focus"));
        return previous;
      });
      await page.waitForFunction(checks => window.handoffChecks > checks, checks);
      await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
      assert.equal(reads.filter(path => path === "/api/study/opening-handoff").length, 1);
      assert.ok(await retry.isVisible());
      await retry.click();
      await waitForJournalAcknowledgement(page, "metadata", key);
      await retry.waitFor({ state: "hidden" });
      assert.equal(reads.filter(path => path === "/api/study/opening-handoff").length, 2);
      assert.deepEqual(writes, []);
    });
  }],
  ["background_pages_complete_all_families_on_one_wakeup", async (browser, surface) => {
    const answerEndpoint = "/api/study/answer";
    const puzzleEndpoint = "/api/study/puzzle-move";
    const openingEndpoint = "/api/study/opening-line";
    const answers = Array.from({ length: 9 }, (_, i) => 20 + i);
    const puzzles = Array.from({ length: 17 }, (_, i) => 100 + i);
    const answerKey = attempt => [dataset, attempt, "reveal"];
    const puzzleKey = play => ["study", dataset, "move", play, 0, "reveal"];
    const openingKey = ["opening-line-v1", dataset, 40, 0, "reveal", ""];
    const puzzleDatabase = "tempo-puzzle-command-journal";
    const expired = route => route.fulfill({ status: 409, json: { code: "stale_attempt" } });
    const fixture = { card: single(), posts: {
      [answerEndpoint]: expired, [puzzleEndpoint]: expired, [openingEndpoint]: expired,
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await page.evaluate(() => { Object.defineProperty(document, "hidden", { value: true, configurable: true }); });
      for (const attempt of answers) {
        await writeStudyJournal(page, "pending", answerKey(attempt),
          { version: 1, dataset, attempt, action: { kind: "reveal" } });
      }
      for (const play of puzzles) {
        await writeStudyJournal(page, "pending", puzzleKey(play),
          { kind: "move", intent: { dataset, play, step: 0, played: null }, issuedFen: nb4.fen }, puzzleDatabase);
      }
      await writeStudyJournal(page, "metadata", openingKey,
        { version: 1, intent: { dataset, run: 40, revision: 0, action: { kind: "reveal" } } });
      await page.evaluate(dataset => {
        const original = IDBObjectStore.prototype.getAll;
        window.studyJournalReads = { answer: 0, puzzle: 0, opening: 0 };
        IDBObjectStore.prototype.getAll = function (range, count) {
          const lower = range?.lower;
          if (this.transaction.db.name === "tempo-puzzle-command-journal" && lower?.[0] === "study" && lower[1] === dataset) {
            window.studyJournalReads.puzzle++;
          } else if (this.name === "pending" && lower?.[0] === dataset) {
            window.studyJournalReads.answer++;
          } else if (this.name === "metadata" && lower?.[0] === "opening-line-v1" && lower[1] === dataset) {
            window.studyJournalReads.opening++;
          }
          return original.call(this, range, count);
        };
        delete document.hidden;
        window.dispatchEvent(new Event("focus"));
      }, dataset);
      await waitForJournalAcknowledgement(page, "pending", answerKey(28));
      await waitForJournalAcknowledgement(page, "pending", puzzleKey(116), puzzleDatabase);
      await waitForJournalAcknowledgement(page, "metadata", openingKey);
      await page.waitForFunction(() => window.studyJournalReads.puzzle >= 18);
      await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
      assert.deepEqual(await page.evaluate(() => window.studyJournalReads),
        { answer: 10, puzzle: 18, opening: 2 }, "A completed family is not scanned on later pages");
      assert.deepEqual(writes.map(([path, intent]) => [path, intent.attempt ?? intent.play ?? intent.run]), [
        ...answers.slice(0, 8).map(id => [answerEndpoint, id]),
        ...puzzles.slice(0, 8).map(id => [puzzleEndpoint, id]),
        [openingEndpoint, 40],
        [answerEndpoint, 28],
        ...puzzles.slice(8).map(id => [puzzleEndpoint, id]),
      ]);
      assert.equal(await button(page, "Retry saved command").count(), 0);
      assert.ok(await button(page, "Reveal answer").isEnabled());
    });
  }],
  ["background_study_pass_shares_answer_budget_with_retry_and_reconciliation", async (browser, surface) => {
    const answerKey = attempt => [dataset, attempt, "reveal"];
    const first = Array.from({ length: 16 }, (_, i) => 20 + i);
    const later = Array.from({ length: 8 }, (_, i) => 40 + i);
    const opening = { dataset, run: 91, revision: 0, action: { kind: "reveal" } };
    let available = false;
    const expired = { status: 409, json: { code: "stale_attempt" } };
    const fixture = { card: single(), posts: {
      "/api/study/answer": (route, intent) => route.fulfill(available || intent.attempt >= 28
        ? expired : { status: 503, json: { error: "Delivery unavailable" } }),
      "/api/study/opening-line": route => route.fulfill(expired),
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      const putAnswers = async attempts => {
        for (const attempt of attempts) {
          await writeStudyJournal(page, "pending", answerKey(attempt),
            { version: 1, dataset, attempt, action: { kind: "reveal" } });
        }
      };
      const waitForSweep = () => page.waitForFunction(() =>
        window.studyAnswerBudget.slice(0, -1).some(pass => pass.includes("end")));
      const checkBudget = async () => {
        const passes = await page.evaluate(() => window.studyAnswerBudget);
        assert.ok(passes.flat().some(read => read.startsWith("check ")), "Observe addressed reconciliation");
        for (const pass of passes) {
          assert.ok(pass.filter(read => read !== "end").length <= 8, JSON.stringify(passes));
        }
      };
      const reveal = button(page, "Reveal answer").and(page.locator(":enabled"));
      await reveal.waitFor();
      await page.evaluate(() => Object.defineProperty(document, "hidden", { value: true, configurable: true }));
      await putAnswers(first);
      await writeStudyJournal(page, "metadata", ["opening-line-v1", dataset, 91, 0, "reveal", ""],
        { version: 1, intent: opening });
      await page.evaluate(dataset => {
        const stores = IDBObjectStore.prototype;
        const { getAll, getKey, get } = stores;
        window.studyAnswerBudget = [[]];
        stores.getAll = function (range, count) {
          const request = getAll.call(this, range, count);
          if (this.name === "pending" && range?.lower?.[0] === dataset) {
            request.addEventListener("success", () => {
              const entry = request.result[0];
              window.studyAnswerBudget.at(-1).push(entry ? `scan ${entry.attempt}` : "end");
            });
          }
          return request;
        };
        stores.getKey = function (key) {
          if (this.name === "pending" && key?.[0] === dataset) {
            window.studyAnswerBudget.at(-1).push(`check ${key[1]}`);
          }
          return getKey.call(this, key);
        };
        stores.get = function (key) {
          if (this.name === "metadata" && key?.[0] === "opening-line-next-v1") window.studyAnswerBudget.push([]);
          return get.call(this, key);
        };
        delete document.hidden;
        window.dispatchEvent(new Event("focus"));
      }, dataset);
      await waitForSweep();
      await checkBudget();
      const opened = writes.findIndex(([endpoint]) => endpoint === "/api/study/opening-line");
      assert.equal(opened, 8, "A different command family progresses while Answer has more pages");
      assert.deepEqual(writes.filter(([endpoint]) => endpoint === "/api/study/answer")
        .map(([, intent]) => intent.attempt), first);
      const retry = button(page, "Retry saved command");
      await retry.waitFor();
      assert.ok(await reveal.isEnabled());

      await putAnswers(later);
      await page.evaluate(() => { window.studyAnswerBudget = [[]]; });
      available = true;
      await retry.click();
      await waitForSweep();
      await retry.waitFor({ state: "hidden" });
      await checkBudget();
      assert.deepEqual(writes.slice(first.length + 1).map(([, intent]) => intent.attempt), [...first.slice(0, 8), ...later]);
    });
  }],
  ...["answer", "puzzle"].flatMap(family => ["match", "conflict", "unjournaled"].map(mode => [
    `background_predecessor_${family}_${mode}_uses_one_pass_slot`, async (browser, surface) => {
      const conflict = mode === "conflict";
      const puzzleCommand = family === "puzzle";
      const database = puzzleCommand ? "tempo-puzzle-command-journal" : "tempo-study-answer-journal";
      const endpoint = puzzleCommand ? "/api/study/puzzle-move" : "/api/study/answer";
      const keyFor = id => puzzleCommand ? ["study", dataset, "move", id, 0, "reveal"] : [dataset, id, "reveal"];
      const valueFor = id => puzzleCommand
        ? { kind: "move", intent: { dataset, play: id, step: 0, played: null } }
        : { version: 1, dataset, attempt: id, action: { kind: "reveal" } };
      const ids = [...Array.from({ length: 16 }, (_, i) => 20 + i), 90];
      const fixture = { card: single(), posts: {
        [endpoint]: (route, intent) => route.fulfill(conflict && (intent.attempt ?? intent.play) === 90
          ? { status: 503, json: { error: "Original decision still pending" } }
          : { status: 409, json: { code: "stale_attempt" } }),
      } };
      await mounted(browser, surface, fixture, async ({ page, writes }) => {
        await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
        await page.evaluate(() => Object.defineProperty(document, "hidden", { value: true, configurable: true }));
        const journaled = mode === "unjournaled" ? ids.slice(0, -1) : ids;
        for (const id of journaled) await writeStudyJournal(page, "pending", keyFor(id), valueFor(id), database);
        await page.evaluate(({ dataset, database, puzzleCommand, conflict }) => {
          const played = conflict ? "c2b4" : null;
          if (puzzleCommand) {
            sessionStorage.setItem("tempo.lichess.v1.study", JSON.stringify({
              kind: "move", intent: { dataset, play: 90, step: 0, played },
            }));
          } else {
            localStorage.setItem("tempo.pending-answer.v2", JSON.stringify({ dataset, attempt: 90, played }));
          }
          const stores = IDBObjectStore.prototype;
          const { getAll, getAllKeys, getKey, get } = stores;
          const belongs = (store, key) => store.name === "pending" && store.transaction.db.name === database &&
            (puzzleCommand ? key?.[0] === "study" && key[1] === dataset : key?.[0] === dataset);
          const id = key => key[puzzleCommand ? 3 : 1];
          window.studyCompatibilityTrace = [[]];
          const note = item => window.studyCompatibilityTrace.at(-1).push(item);
          stores.getAll = function (range, count) {
            const request = getAll.call(this, range, count);
            if (belongs(this, range?.lower)) request.addEventListener("success", () => {
              const entry = request.result[0];
              note(entry ? `scan ${entry.attempt ?? entry.intent.play}` : "end");
            });
            return request;
          };
          stores.getAllKeys = function (range, count) {
            if (belongs(this, range?.lower)) note(`guard ${id(range.lower)}`);
            return getAllKeys.call(this, range, count);
          };
          stores.getKey = function (key) {
            if (belongs(this, key)) note(`check ${id(key)}`);
            return getKey.call(this, key);
          };
          stores.get = function (key) {
            if (belongs(this, key)) note(`payload ${id(key)}`);
            if (this.name === "metadata" && key?.[0] === "opening-line-next-v1") window.studyCompatibilityTrace.push([]);
            return get.call(this, key);
          };
          delete document.hidden;
          window.dispatchEvent(new Event("focus"));
        }, { dataset, database, puzzleCommand, conflict });
        await page.waitForFunction(() => window.studyCompatibilityTrace.slice(0, -1).some(pass => pass.includes("end")));
        const trace = await page.evaluate(() => window.studyCompatibilityTrace);
        assert.ok(trace[0].includes("guard 90"), JSON.stringify(trace));
        assert.equal(trace[0].includes("payload 90"), mode === "match", JSON.stringify(trace));
        assert.equal(trace[0].filter(entry => entry.startsWith("scan ")).length, 7, JSON.stringify(trace));
        for (const pass of trace) {
          assert.ok(pass.filter(entry => entry !== "end" && !entry.startsWith("payload ")).length <= 8, JSON.stringify(trace));
        }
        assert.deepEqual(writes.map(([path, intent]) => [path, intent.attempt ?? intent.play, intent.played]),
          ids.map(id => [endpoint, id, null]));
        if (conflict) await button(page, "Retry saved command").waitFor();
      });
    },
  ])),
  ["background_recovery_reaches_later_entries_after_failures", async (browser, surface) => {
    const first = 101;
    const last = 109;
    const attempts = [];
    const fixture = { card: single(), posts: { "/api/study/answer": (route, intent) => {
      attempts.push(intent.attempt);
      if (intent.attempt < last) return route.fulfill({ status: 503, json: { error: "Test unavailable" } });
      return route.fulfill({ status: 409, json: { code: "stale_attempt", error: "Attempt expired" } });
    } } };
    await mounted(browser, surface, fixture, async ({ page }) => {
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      for (let attempt = first; attempt <= last; attempt += 1) {
        await writeStudyJournal(page, "pending", [dataset, attempt, "reveal"],
          { version: 1, dataset, attempt, action: { kind: "reveal" } });
      }
      const settled = page.waitForResponse(response =>
        response.url().endsWith("/api/study/answer") && response.status() === 409);
      await page.evaluate(() => window.dispatchEvent(new Event("focus")));
      const retry = button(page, "Retry saved command");
      await retry.waitFor();
      await settled;
      await waitForJournalAcknowledgement(page, "pending", [dataset, last, "reveal"]);
      await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
      assert.deepEqual(attempts, [101, 102, 103, 104, 105, 106, 107, 108, 109]);
      assert.ok(await retry.isVisible());
      assert.ok(await button(page, "Reveal answer").isEnabled());
    });
  }],
  ["background_recovery_interruption_preserves_retry", async (browser, surface) => {
    const attempt = 101;
    let deliveries = 0;
    const fixture = { card: single(), posts: { "/api/study/answer": route => {
      deliveries += 1;
      return route.fulfill({ status: 503, json: { error: "Test unavailable" } });
    } } };
    await mounted(browser, surface, fixture, async ({ page }) => {
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await writeStudyJournal(page, "pending", [dataset, attempt, "reveal"],
        { version: 1, dataset, attempt, action: { kind: "reveal" } });
      await page.evaluate(() => window.dispatchEvent(new Event("focus")));
      const retry = button(page, "Retry saved command");
      await retry.waitFor();
      await page.evaluate(dataset => {
        const getKey = IDBObjectStore.prototype.getKey;
        IDBObjectStore.prototype.getKey = function (key) {
          const request = getKey.call(this, key);
          if (this.name === "pending" && key?.[0] === dataset) {
            IDBObjectStore.prototype.getKey = getKey;
            Object.defineProperty(document, "hidden", { configurable: true, value: true });
            document.dispatchEvent(new Event("visibilitychange"));
            request.addEventListener("success", () => {
              requestAnimationFrame(() => requestAnimationFrame(() => { window.backgroundScanInterrupted = true; }));
            });
          }
          return request;
        };
      }, dataset);
      await retry.click();
      await page.waitForFunction(() => window.backgroundScanInterrupted);
      assert.equal(deliveries, 1, "The interrupted pass never delivered the saved Answer");
      assert.ok(await retry.isVisible());
    });
  }],
  ["background_handoff_keeps_current_reader_available", async (browser, surface) => {
    const held = Promise.withResolvers();
    const pending = Promise.withResolvers();
    const fixture = { card: single(), openTactics: true, handoff: async route => {
      pending.resolve();
      await held.promise;
      return route.fulfill({ json: true }).catch(() => {});
    } };
    await mounted(browser, surface, fixture, async ({ page, reads }) => {
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await writeStudyJournal(page, "metadata", ["opening-line-next-v1", dataset], { dataset, run: 15, revision: 4 });
      await page.evaluate(() => window.dispatchEvent(new Event("focus")));
      const deadline = AbortSignal.timeout(4000);
      try {
        await Promise.race([pending.promise, new Promise((_, reject) => {
          deadline.addEventListener("abort", () => reject(new Error("The addressed handoff read did not start")));
        })]);
        await button(page, "Tactics").click();
        await button(page, "Study").click();
        await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
        assert.equal(reads.filter(path => path === "/api/study").length, 2);
      } finally {
        held.resolve();
      }
    });
  }],
  ["stale_background_recovery_fences_next", async (browser, surface) => {
    const replacement = "replacement-dataset";
    const held = Promise.withResolvers();
    const fixture = { card: single(singleResult()), posts: {
      "/api/study/answer": async (route, intent) => {
        if (intent.attempt === 9) {
          await held.promise;
          return route.fulfill({ json: singleResult() });
        }
        assert.deepEqual(intent, { dataset, attempt: 4, played: null });
        fixture.card = null;
        fixture.contextDataset = replacement;
        return route.fulfill({ status: 409, json: { code: "stale_dataset", error: "Study dataset changed" } });
      },
      "/api/study/next": (route, intent) => {
        assert.deepEqual(intent, { dataset: replacement, after: null });
        fixture.card = { ...single(), dataset: replacement };
        return route.fulfill({ json: fixture.card });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes, reads }) => {
      await button(page, "Next card").and(page.locator(":enabled")).waitFor();
      const delivering = page.waitForRequest(request => request.url().endsWith("/api/study/answer") &&
        request.postDataJSON().attempt === 9);
      await writeStudyJournal(page, "pending", [dataset, 9, "reveal"],
        { version: 1, dataset, attempt: 9, action: { kind: "reveal" } });
      await page.evaluate(() => window.dispatchEvent(new Event("focus")));
      try {
        await delivering;
        await writeStudyJournal(page, "pending", [dataset, 4, "reveal"],
          { version: 1, dataset, attempt: 4, action: { kind: "reveal" } });
        await page.evaluate(() => window.dispatchEvent(new Event("focus")));
      } finally {
        held.resolve();
      }
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      assert.deepEqual(writes.map(([route]) => route), ["/api/study/answer", "/api/study/answer", "/api/study/next"]);
      assert.equal(reads.filter(route => route === "/api/study").length, 2);
      assert.equal(reads.filter(route => route === "/api/context").length, 1);
    });
  }],
  ["stale_handoff_status_fences_next", async (browser, surface) => {
    const replacement = "replacement-dataset";
    const fixture = { card: single(singleResult()), handoff: route => {
      fixture.card = null;
      fixture.contextDataset = replacement;
      return route.fulfill({ status: 409, json: { code: "stale_dataset", error: "Study dataset changed" } });
    }, posts: {
      "/api/study/next": (route, intent) => {
        assert.deepEqual(intent, { dataset: replacement, after: null });
        fixture.card = { ...single(), dataset: replacement };
        return route.fulfill({ json: fixture.card });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes, reads }) => {
      await button(page, "Next card").and(page.locator(":enabled")).waitFor();
      await writeStudyJournal(page, "metadata", ["opening-line-next-v1", dataset], { dataset, run: 15, revision: 4 });
      await page.evaluate(() => window.dispatchEvent(new Event("focus")));
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      assert.deepEqual(writes, [["/api/study/next", { dataset: replacement, after: null }]]);
      assert.equal(reads.filter(route => route === "/api/study/opening-handoff").length, 1);
      assert.equal(reads.filter(route => route === "/api/context").length, 1);
    });
  }],
  ["late_handoff_status_cannot_send_next_after_stale_foreground_next", async (browser, surface) => {
    const replacement = "replacement-dataset";
    const oldStatus = Promise.withResolvers();
    const fixture = { card: single(singleResult()), handoff: async route => {
      await oldStatus.promise;
      return route.fulfill({ json: false }).catch(() => {});
    }, posts: {
      "/api/study/next": (route, intent) => {
        if (intent.dataset === dataset && intent.after === 7) {
          fixture.card = null;
          fixture.contextDataset = replacement;
          return route.fulfill({ status: 409, json: { code: "stale_dataset", error: "Study dataset changed" } });
        }
        assert.deepEqual(intent, { dataset: replacement, after: null });
        fixture.card = { ...single(), dataset: replacement };
        return route.fulfill({ json: fixture.card });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes, reads }) => {
      await button(page, "Next card").and(page.locator(":enabled")).waitFor();
      const parked = page.waitForRequest(request => request.url().includes("/api/study/opening-handoff?"));
      await writeStudyJournal(page, "metadata", ["opening-line-next-v1", dataset], { dataset, run: 15, revision: 4 });
      await page.evaluate(() => window.dispatchEvent(new Event("focus")));
      try {
        await parked;
        await button(page, "Next card").click();
        await button(page, "Retry next card").waitFor();
      } finally {
        oldStatus.resolve();
      }
      await button(page, "Retry next card").click();
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      assert.deepEqual(writes, [["/api/study/next", { dataset, after: 7 }],
        ["/api/study/next", { dataset: replacement, after: null }]]);
      assert.equal(reads.filter(route => route === "/api/context").length, 1);
    });
  }],
  ["queued_leave_keeps_its_dataset_after_replacement", async (browser, surface) => {
    const background = Promise.withResolvers();
    const leave = Promise.withResolvers();
    const fixture = { card: openingCard(new Chess().fen()), posts: {
      "/api/study/answer": async route => {
        await background.promise;
        fixture.card = { ...single(), dataset: "replacement-dataset" };
        return route.fulfill({ status: 409, json: { code: "stale_dataset", error: "Study dataset changed" } });
      },
      "/api/study/opening-line": async (route, intent) => {
        await leave.promise;
        return route.fulfill({ json: { ...intent, view: null } });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await button(page, "Leave line").and(page.locator(":enabled")).waitFor();
      const pending = page.waitForRequest(request => request.url().endsWith("/api/study/answer"));
      await writeStudyJournal(page, "pending", [dataset, 4, "reveal"],
        { version: 1, dataset, attempt: 4, action: { kind: "reveal" } });
      await page.evaluate(() => window.dispatchEvent(new Event("focus")));
      try {
        await pending;
        const leaving = page.waitForRequest(request => request.url().endsWith("/api/study/opening-line"));
        await button(page, "Leave line").click();
        await leaving;
        await page.evaluate(() => {
          Object.defineProperty(document, "hidden", { value: true, configurable: true });
          document.dispatchEvent(new Event("visibilitychange"));
        });
        leave.resolve();
        await page.locator("cg-board").waitFor({ state: "detached" });
        background.resolve();
        assert.equal(await button(page, "Reveal answer").count(), 0);
      } finally {
        leave.resolve();
        background.resolve();
        await page.evaluate(() => {
          delete document.hidden;
          document.dispatchEvent(new Event("visibilitychange"));
        });
      }
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      const previous = await readStudyJournal(page, "metadata", ["opening-line-next-v1", dataset]);
      assert.equal(previous.dataset, dataset);
      assert.deepEqual(writes.map(([path]) => path), ["/api/study/answer", "/api/study/opening-line"]);
    });
  }],
  ["stale_leave_next_keeps_the_handoff_until_its_dataset_returns", async (browser, surface) => {
    const replacement = "replacement-dataset";
    const card = openingCard(new Chess().fen());
    const { run, revision } = card.opening;
    const leaveKey = ["opening-line-next-v1", dataset];
    const stale = route => route.fulfill({
      status: 409, json: { code: "stale_dataset", error: "Study dataset changed" },
    });
    const fixture = { card, handoff: route => {
      const address = new URL(route.request().url()).searchParams;
      assert.deepEqual(Object.fromEntries(address), { dataset, run: String(run), revision: String(revision) });
      return route.fulfill({ json: true });
    }, posts: {
      "/api/study/opening-line": (route, intent) => route.fulfill({ json: { ...intent, view: null } }),
      "/api/study/next": (route, intent) => {
        assert.deepEqual(intent, { dataset, after: null });
        fixture.card = { ...single(), dataset: replacement };
        return stale(route);
      },
      "/api/study/answer": (route, intent) => {
        assert.equal(intent.dataset, replacement);
        fixture.card = single();
        return stale(route);
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes, reads }) => {
      await button(page, "Leave line").click();
      await button(page, "Retry").click();
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      assert.deepEqual(await readStudyJournal(page, "metadata", leaveKey), { dataset, run, revision });
      assert.equal(await readStudyJournal(page, "metadata", ["opening-line-settled-v1", dataset]), undefined);
      const probed = page.waitForResponse(response => response.url().includes("/api/study/opening-handoff?"));
      await button(page, "Reveal answer").click();
      assert.equal((await probed).status(), 200);
      assert.deepEqual(writes.map(([path]) => path), ["/api/study/opening-line", "/api/study/next", "/api/study/answer"]);
      assert.equal(reads.filter(route => route === "/api/study").length, 3);
    });
  }],
  ...["dataset", "step"].map(change => [`obsolete_puzzle_delivery_cannot_block_the_replacement_${change}`, async (browser, surface) => {
    const oldMove = Promise.withResolvers();
    const background = Promise.withResolvers();
    const basis = change === "dataset" ? "replacement-dataset" : dataset;
    const route = change === "dataset" ? nb4 : longer;
    const step = change === "dataset" ? 0 : 2;
    const replacement = { ...puzzle(route, step), dataset: basis };
    const fixture = { card: studyPuzzle(puzzle(longer), longer), posts: {
      "/api/study/answer": async request => {
        await background.promise;
        fixture.card = { ...studyPuzzle(replacement, route), dataset: basis };
        return request.fulfill({ status: 409, json: { code: "stale_dataset", error: "Study dataset changed" } });
      },
      "/api/study/puzzle-move": async (request, intent) => {
        if (intent.dataset === dataset && intent.step === 0) {
          await oldMove.promise;
          return request.fulfill({ status: 503, json: { error: "Old puzzle delivery failed" } }).catch(() => {});
        }
        assert.deepEqual(intent, { dataset: basis, play: 11, step, played: null });
        return request.fulfill({ json: { ...puzzle(route, step, "Again"), dataset: basis, before_fen: replacement.fen } });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      const revealed = button(page, "Reveal answer").and(page.locator(":enabled"));
      await revealed.waitFor();
      const parkedAnswer = page.waitForRequest(request => request.url().endsWith("/api/study/answer"));
      await writeStudyJournal(page, "pending", [dataset, 4, "reveal"],
        { version: 1, dataset, attempt: 4, action: { kind: "reveal" } });
      await page.evaluate(() => window.dispatchEvent(new Event("focus")));
      try {
        await parkedAnswer;
        const parkedMove = page.waitForRequest(request => request.url().endsWith("/api/study/puzzle-move"));
        await revealed.click();
        await parkedMove;
        background.resolve();
        await boardMatches(page, position(route, step));
        await revealed.waitFor();
        const failure = page.waitForResponse(response => response.url().endsWith("/api/study/puzzle-move") && response.status() === 503);
        oldMove.resolve();
        await failure;
        await revealed.click();
        await feedback(page, route, step);
        assert.equal(await button(page, "Retry").count(), 0);
        assert.deepEqual(writes.filter(([path, intent]) => path === "/api/study/puzzle-move" &&
          intent.dataset === basis && intent.step === step), [["/api/study/puzzle-move", { dataset: basis, play: 11, step, played: null }]]);
      } finally {
        background.resolve();
        oldMove.resolve();
      }
    });
  }]),
  ["single_answer_keeps_the_drop_while_journal_admits", async (browser, surface) => {
    const fixture = { card: single(), posts: {
      "/api/study/answer": (route, intent) => {
        assert.deepEqual(intent, { dataset, attempt: 7, played: "c2b4" });
        return route.fulfill({ json: singleResult() });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await page.evaluate(() => {
        const open = indexedDB.open.bind(indexedDB);
        const hold = new Promise(resolve => { window.releaseStudyJournal = resolve; });
        indexedDB.open = (...args) => {
          const request = open(...args);
          Object.defineProperty(request, "onsuccess", { set(listener) {
            request.addEventListener("success", event => { hold.then(() => listener(event)); });
          } });
          return request;
        };
      });
      try {
        await move(page, "c2b4");
        await button(page, "Reveal answer").and(page.locator(":disabled")).waitFor();
        await boardMatches(page, position(nb4));
        assert.equal(writes.length, 0, "Delivery must wait for the journal commit");
      } finally {
        await page.evaluate(() => window.releaseStudyJournal());
      }
      await feedback(page, nb4, 0);
      assert.equal(writes.length, 1);
    });
  }],
  ["already_settled_leave_refreshes_the_successor", async (browser, surface) => {
    const card = openingCard(new Chess().fen());
    const fixture = { card };
    await mounted(browser, surface, fixture, async ({ page, writes, reads }) => {
      await button(page, "Leave line").and(page.locator(":enabled")).waitFor();
      const { run, revision } = card.opening;
      await writeStudyJournal(page, "metadata", ["opening-line-settled-v1", dataset], { dataset, run, revision });
      fixture.card = single();
      await button(page, "Leave line").click();
      await page.getByText("White to move", { exact: true }).waitFor();
      assert.deepEqual(writes, []);
      assert.equal(reads.filter(route => route === "/api/study").length, 2);
    });
  }],
  ["empty_study_refreshes_after_add_more", async (browser, surface) => {
    const day = "2026-12-01";
    let added = 0;
    const fixture = { card: null, counts: route => route.fulfill({ json: {
      dataset, day, new: added, reviews: 0, preparing: false,
    } }), posts: {
      "/api/study/next": route => route.fulfill({ json: added ? single() : null }),
      "/api/study/add-new": route => {
        added = 1;
        return route.fulfill({ json: { status: "added", added } });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await page.getByText("No study cards are ready now.", { exact: true }).waitFor();
      await page.getByText("0 new · 0 reviews", { exact: true }).waitFor();
      await button(page, "Add more").click();
      await page.getByLabel("Extra cards today").fill("1");
      const [receipt] = await Promise.all([
        page.waitForResponse(response => response.url() === origin + "/api/study/add-new" &&
          response.request().method() === "POST"),
        button(page, "Add cards").click(),
      ]);
      assert.equal(receipt.status(), 200);
      assert.deepEqual(await receipt.json(), { status: "added", added: 1 });
      await page.getByText("Added 1 opening move.", { exact: true }).waitFor();
      await page.getByText("1 new · 0 reviews", { exact: true }).waitFor();
      await page.getByText("Check whether study cards are ready.", { exact: true }).waitFor();
      assert.equal(await page.getByText("No study cards are ready now.", { exact: true }).count(), 0);
      assert.deepEqual(writes.map(([endpoint]) => endpoint), ["/api/study/next", "/api/study/add-new"]);
      const { request, ...scope } = writes[1][1];
      assert.match(request, /^[0-9a-f]{32}$/);
      assert.deepEqual(scope, { dataset, day, kind: "opening", quantity: 1 });
      await button(page, "Check again").click();
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      assert.deepEqual(writes[2], ["/api/study/next", { dataset, after: null }]);
    });
  }],
  ...[
    ["typed_reviews", { reviews: { at_least: 37 } }],
    ["day_rollover", { day: "2026-12-02" }],
  ].map(([change, delta]) => [`empty_study_invalidates_on_${change}`, async (browser, surface) => {
    let counts = { dataset, day: "2026-12-01", new: 0, reviews: 0, preparing: false };
    const fixture = { card: null, counts: route => route.fulfill({ json: counts }), posts: {
      "/api/study/next": route => route.fulfill({ json: null }),
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await page.getByText("No study cards are ready now.", { exact: true }).waitFor();
      await page.getByText("0 new · 0 reviews", { exact: true }).waitFor();
      if (change === "day_rollover") {
        counts = { ...counts, ...delta, preparing: true };
        await page.evaluate(() => window.dispatchEvent(new Event("focus")));
        await page.getByText("Preparing today’s study cards…", { exact: true }).waitFor();
      }
      counts = { ...counts, ...delta, preparing: false };
      await page.evaluate(() => window.dispatchEvent(new Event("focus")));
      if (change === "typed_reviews") await page.getByText("0 new · 37+ reviews", { exact: true }).waitFor();
      await page.getByText("Check whether study cards are ready.", { exact: true }).waitFor();
      assert.deepEqual(writes, [["/api/study/next", { dataset, after: null }]]);
    });
  }]),
  ["leave_ack_is_newer_than_an_empty_next", async (browser, surface) => {
    let next = 0;
    const fixture = { card: null, posts: {
      "/api/study/next": route => {
        next += 1;
        if (next === 1) return route.fulfill({ json: null });
        if (next === 2) return route.abort();
        fixture.card = single();
        return route.fulfill({ json: fixture.card });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await button(page, "Check again").and(page.locator(":enabled")).waitFor();
      await writeStudyJournal(page, "metadata", ["opening-line-next-v1", dataset], { dataset, run: 15, revision: 4 });
      await page.evaluate(() => {
        const remove = IDBObjectStore.prototype.delete;
        IDBObjectStore.prototype.delete = function (key) {
          const request = remove.call(this, key);
          if (Array.isArray(key) && key[0] === "opening-line-next-v1") this.transaction.abort();
          return request;
        };
        window.dispatchEvent(new Event("focus"));
      });
      await page.getByRole("alert").waitFor();
      assert.equal(writes.length, 2, "The new Leave needs a Next of its own");
      await button(page, "Retry").click();
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      assert.deepEqual(writes, Array(3).fill(["/api/study/next", { dataset, after: null }]));
    });
  }],

  ...["normal", "slow", "automatic", "automatic_long", "automatic_glide_change"].map(mode => [`opening_trajectory_${mode}`, async (browser, surface) => {
    const compact = mode === "automatic_long";
    const automatic = mode.startsWith("automatic");
    const glideChange = mode === "automatic_glide_change";
    const route = { fen: new Chess().fen(), moves: ["e2e4", "c7c6", "d2d4"] };
    const card = openingCard(route.fen, automatic ? "replay" : "recall");
    if (compact) card.opening.repertoire_label = "W".repeat(160);
    const accepted = openingSuccess(card, route);
    // A transport extension cannot choose the board's presentation lifecycle.
    if (mode === "normal") accepted.opening.feedback.reset = true;
    const next = { ...card, fen: accepted.fen, legal: legal(accepted.fen),
      opening: { ...card.opening, revision: 2, index: 1, role: "scheduled" } };
    const go = Promise.withResolvers();
    let observedPage;
    const fixture = { card, delayMs: mode === "slow" ? 500 : 100, glideMs: glideChange ? 500 : undefined, posts: {
      "/api/study/opening-line": async (intercepted, intent) => {
        if (intent.action.kind !== "advance") await go.promise;
        else if (glideChange) {
          assert.equal(await observedPage.locator("cg-board piece.anim").count(), 0,
            "A shortened glide setting cannot advance while the current 500 ms move is still animating");
        }
        return intercepted.fulfill({ json: { ...intent, view: intent.action.kind === "advance" ? next : accepted } });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes, reads }) => {
      observedPage = page;
      await page.locator("cg-board piece").first().waitFor();
      await trackOpeningMotion(page, compact);
      const advanced = page.waitForRequest(request => request.url().endsWith("/api/study/opening-line") &&
        request.postDataJSON().action.kind === "advance");
      if (!automatic) {
        await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
        await move(page, "e2e4");
      }
      go.resolve();
      if (glideChange) {
        await page.locator("cg-board piece.black.pawn.anim").waitFor({ state: "attached" });
        await page.evaluate(() => {
          const key = "tempo-v2-piece-glide-ms";
          localStorage.setItem(key, "80");
          window.dispatchEvent(new StorageEvent("storage", {
            key, oldValue: "500", newValue: "80", storageArea: localStorage,
          }));
        });
      }
      await advanced;
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await page.waitForFunction(() => Math.abs(window.openingMotion.black.at(-1)?.rank - 2) < .005);
      const { black, white, visibleFrames, unlockedBeforeSettle, boardReplaced } = await page.evaluate(() => ({
        ...window.openingMotion, boardReplaced: document.querySelector("cg-board") !== window.openingMotion.board,
      }));
      const offsets = black.map(({ rank }) => rank);
      assert.ok(offsets.some(rank => rank > 1.03 && rank < 1.97), JSON.stringify(offsets));
      assert.ok(offsets.every((rank, i) => !i || rank >= offsets[i - 1] - .005),
        `c7–c6 must move forward once at ${mode}: ${JSON.stringify(offsets)}`);
      assert.ok(Math.abs(offsets.at(-1) - 2) < .005);
      assert.equal(boardReplaced, false, "One board must render the full segment");
      assert.equal(unlockedBeforeSettle, false, "Input must wait for visible movement to settle");
      if (automatic) {
        assert.ok(!reads.includes("/api/study/game-departure"), "Automatic replay cannot request a game cue");
        const firstReplyFrame = black.find(({ rank }) => rank > 1.01).at;
        assert.ok(white.some(({ rank }) => rank < 5.9 && rank > 4.1), JSON.stringify(white));
        assert.ok(white.find(({ rank }) => rank <= 4.005).at < firstReplyFrame,
          "The learner move must settle before the opponent moves");
      }
      if (compact) {
        assert.deepEqual([...new Set(visibleFrames.map(({ color }) => color))], ["white", "black"]);
        assert.ok(visibleFrames.every(({ headingVisible, pawnVisible }) => headingVisible && pawnVisible),
          JSON.stringify(visibleFrames.find(frame => !frame.headingVisible || !frame.pawnVisible)));
      }
      await page.getByRole("heading", { name: `${card.opening.repertoire_label}`, exact: true }).waitFor();
      await page.getByText("Your move", { exact: true }).waitFor();
      assert.deepEqual(writes.map(([, intent]) => intent.action.kind), [automatic ? "replay" : "play", "advance"]);
      await noRetiredControls(page);
    });
  }, mode === "automatic_long" ? { width: 320, height: 568 } : undefined]),
  ["opening_repeated_move_text", async (browser, surface) => {
    const route = { fen: new Chess().fen(), moves: ["g1f3", "g8f6", "f3g1", "f6g8", "g1f3", "g8f6"] };
    const card = openingCard(route.fen, "replay");
    card.opening.prompts = 4;
    const endpoints = [];
    let page;
    const fixture = { card, posts: { "/api/study/opening-line": async (intercepted, intent) => {
      const replay = intent.action.kind === "replay";
      const index = Math.floor(intent.revision / 2);
      const after = position(route, (index + 1) * 2);
      if (!replay) {
        // Advance cannot precede the displayed reply. The final FEN alone
        // would miss playback of identical moves at revisions 1 and 5.
        await boardMatches(page, after);
        endpoints.push(intent.revision);
      }
      const playable = !replay && index === 2;
      const view = { ...card, fen: after.fen(), legal: playable ? legal(after.fen()) : [],
        opening: { ...card.opening, revision: intent.revision + 1, index: index + Number(!replay),
          phase: replay ? "accepted" : "prompt", role: replay ? null : playable ? "scheduled" : "replay",
          feedback: replay ? { before: position(route, index * 2).fen(), moves: route.moves.slice(index * 2, index * 2 + 2),
            correct: true, shown: null, rating: null } : null } };
      await intercepted.fulfill({ json: { ...intent, view } });
    } } };
    await mounted(browser, surface, fixture, async ({ page: mountedPage, writes }) => {
      page = mountedPage;
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      assert.deepEqual(writes.map(([, intent]) => [intent.revision, intent.action.kind]),
        [[0, "replay"], [1, "advance"], [2, "replay"], [3, "advance"], [4, "replay"], [5, "advance"]]);
      assert.deepEqual(endpoints, [1, 3, 5]);
    });
  }],
  ["opening_unlabelled_receipt_recovery", async (browser, surface) => {
    const route = { fen: new Chess().fen(), moves: ["e2e4", "c7c6"] };
    const card = openingCard(route.fen);
    const accepted = openingSuccess(card, route);
    const legacy = { ...accepted, opening: { ...accepted.opening, repertoire_label: undefined } };
    const next = { ...legacy, fen: accepted.fen, legal: legal(accepted.fen),
      opening: { ...legacy.opening, revision: 2, index: 1, role: "scheduled", phase: "prompt", feedback: null } };
    let lost = false;
    const fixture = { card, openingLabel: route => route.fulfill({ json: "Test repertoire" }),
      posts: { "/api/study/opening-line": (intercepted, intent) => {
      const view = intent.action.kind === "play" ? legacy : next;
      fixture.card = intent.action.kind === "play" ? accepted : view;
      if (!lost) {
        lost = true;
        return intercepted.abort();
      }
      return intercepted.fulfill({ json: { ...intent, view } });
    } } };
    await mounted(browser, surface, fixture, async ({ page, writes, reads }) => {
      await page.getByRole("heading", { name: "Test repertoire" }).waitFor();
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await move(page, "e2e4");
      await button(page, "Retry").click();
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      assert.deepEqual(writes.map(([, intent]) => intent.action.kind), ["play", "play", "advance"]);
      assert.deepEqual(writes[0], writes[1], "An uncertain delivery retries the exact command");
      assert.equal(reads.filter(url => url === "/api/study").length, 1);
      await page.reload();
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      assert.equal(writes.length, 3, "Reload must not redeliver an accepted command");
    });
  }],
  ...["retry", "remount", "in-flight"].map(recovery => [`opening_journal_${recovery}`, async (browser, surface) => {
    const card = openingCard(new Chess().fen());
    const receipt = { ...card, opening: { ...card.opening, repertoire_label: undefined, revision: 1,
      phase: "correction", role: null, guide: "e2e4", assessment: 22,
      feedback: { before: card.fen, correct: false, moves: [], shown: "e2e4", rating: "Again" } } };
    const current = { ...receipt, opening: { ...receipt.opening, repertoire_label: "Test repertoire" } };
    const gate = Promise.withResolvers();
    const received = Promise.withResolvers();
    const fixture = { card, openTactics: true, posts: { "/api/study/opening-line": async (intercepted, intent) => {
      assert.equal(intent.action.kind, "reveal");
      received.resolve();
      if (recovery === "in-flight") await gate.promise;
      fixture.card = current;
      await intercepted.fulfill({ json: { ...intent, view: receipt } });
    } } };
    await mounted(browser, surface, fixture, async ({ page, writes, reads }) => {
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      if (recovery === "in-flight") {
        await page.evaluate(() => {
          const getAll = IDBObjectStore.prototype.getAll;
          IDBObjectStore.prototype.getAll = function (range, count) {
            const request = getAll.call(this, range, count);
            if (range?.lower?.[0] === "opening-line-v1") {
              request.addEventListener("success", () => { window.openingRecoveryRead = request.result.length > 0; });
            }
            return request;
          };
        });
      } else {
        await page.evaluate(() => {
          const remove = IDBObjectStore.prototype.delete;
          IDBObjectStore.prototype.delete = function (key) {
            const request = remove.call(this, key);
            if (Array.isArray(key) && key[0] === "opening-line-v1") {
              IDBObjectStore.prototype.delete = remove;
              this.transaction.abort();
            }
            return request;
          };
        });
      }
      await button(page, "Reveal answer").click();
      await received.promise;
      try {
        if (recovery !== "in-flight") {
          await page.getByRole("alert").filter({ hasText: "Tempo received the opening response" }).waitFor();
          assert.ok(await button(page, "Reveal answer").isDisabled());
          assert.equal(reads.filter(url => url === "/api/study").length, 1, "Hold Current until acknowledgement commits");
        }
        if (recovery === "retry") {
          await button(page, "Retry").click();
        } else {
          await button(page, "Tactics").click();
          await button(page, "Study").click();
          if (recovery === "in-flight") {
            await page.waitForFunction(() => window.openingRecoveryRead);
            assert.equal(writes.length, 1);
          }
        }
      } finally {
        gate.resolve();
      }
      await button(page, "Play shown move").and(page.locator(":enabled")).waitFor();
      assert.equal(writes.length, 1, "Recovery settles the known receipt without posting it again");
      // Current can render a newer correction while the older receipt is
      // acknowledged in the background. Reload after that transaction commits.
      await waitForJournalAcknowledgement(page, "metadata",
        ["opening-line-v1", dataset, card.opening.run, card.opening.revision, "reveal", ""]);
      await page.reload();
      await button(page, "Play shown move").and(page.locator(":enabled")).waitFor();
      assert.equal(writes.length, 1, "A committed acknowledgement survives reload");
    });
  }]),
  ...["slow", "failed", "missing"].map(labelState => [`opening_label_${labelState}_does_not_hold_study`, async (browser, surface) => {
    const start = new Chess();
    const arrived = new Chess();
    play(arrived, "e2e4");
    const card = openingCard(arrived.fen());
    // Predecessor Current had no inline label. Keep this fixture on that
    // payload so it still proves input and commands tolerate its optional read.
    delete card.opening.repertoire_label;
    card.color = "black";
    card.opening.arrival = { fen: start.fen(), moves: ["e2e4"] };
    const labelStarted = Promise.withResolvers();
    const releaseLabel = Promise.withResolvers();
    const correction = { ...card, opening: { ...card.opening, arrival: undefined, revision: 1, phase: "correction",
      role: null, guide: "c7c6", assessment: 22,
      feedback: { before: card.fen, correct: false, moves: [], shown: "c7c6", rating: "Again" } } };
    const fixture = { card, delayMs: 100, glideMs: 100,
      openingLabel: async route => {
        labelStarted.resolve();
        if (labelState === "slow") await releaseLabel.promise;
        if (labelState === "failed") return route.fulfill({ status: 503, json: { code: "view_unavailable" } });
        return route.fulfill({ json: labelState === "missing" ? null : "Test repertoire" });
      },
      posts: { "/api/study/opening-line": async (route, intent) => {
        assert.deepEqual(intent.action, { kind: "reveal" });
        await route.fulfill({ json: { ...intent, view: correction } });
      } },
    };
    await mounted(browser, surface, fixture, async ({ page, writes, reads }) => {
      await labelStarted.promise;
      try {
        await page.getByRole("heading", { name: "Opening line", exact: true }).waitFor();
        await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
        await boardMatches(page, arrived);
        await button(page, "Reveal answer").click();
        await button(page, "Play shown move").and(page.locator(":enabled")).waitFor();
        assert.deepEqual(writes.map(([, intent]) => intent.action.kind), ["reveal"]);
        assert.equal(reads.filter(url => url === "/api/study").length, 1);
      } finally {
        releaseLabel.resolve();
      }
      const label = labelState === "slow" ? "Test repertoire" : "Opening line";
      await page.getByRole("heading", { name: `${label}`, exact: true }).waitFor();
    });
  }]),
  ...[
    ["opening_label_survives_receipt_without_metadata", [], "e2e4"],
    ["opening_compact_correction_heading", [], "e2e4", { width: 320, height: 568 }],
    ["opening_compact_advanced_pawn_heading", ["e2e4", "d7d5", "e4e5", "b7b6"], "e5e6", { width: 320, height: 568 }],
    ["opening_compact_long_correction_heading", ["e2e4", "d7d5", "e4e5", "b7b6"], "e5e6", { width: 320, height: 568 },
      "W".repeat(160)],
  ].map(([name, lead, movement, viewport, label = "Test repertoire"]) => [name, async (browser, surface) => {
    const start = position({ fen: new Chess().fen(), moves: lead });
    const card = openingCard(start.fen());
    card.opening.repertoire_label = label;
    const correction = { ...card, opening: { ...card.opening, revision: 1, phase: "correction", role: null,
      guide: movement, assessment: 22,
      feedback: { before: card.fen, correct: false, moves: [], shown: movement, rating: "Again" } } };
    play(start, movement);
    const opponent = start.moves({ verbose: true }).find(move => !move.captured).lan;
    play(start, opponent);
    const accepted = { ...correction, fen: start.fen(), legal: [],
      opening: { ...correction.opening, guide: undefined, repertoire_label: undefined, revision: 2, phase: "accepted",
        feedback: { ...correction.opening.feedback, moves: [movement, opponent] } } };
    const next = { ...card, attempt: 8, opening: { ...card.opening, run: 8, repertoire_label: undefined } };
    const prompt = { ...accepted, legal: legal(accepted.fen),
      opening: { ...accepted.opening, revision: 3, phase: "prompt", index: 1, role: "scheduled", assessment: null, feedback: null } };
    const fixture = { card: viewport ? card : correction,
      openingLabel: (route, run) => route.fulfill({ json: run === 7 ? label : null }), posts: {
      "/api/study/next": route => route.fulfill({ json: next }),
      "/api/study/opening-line": (route, intent) => {
        if (intent.action.kind === "leave") return route.fulfill({ json: { ...intent, view: null } });
        if (intent.action.kind === "reveal") {
          fixture.card = correction;
          return route.fulfill({ json: { ...intent, view: correction } });
        }
        if (intent.action.kind === "advance") {
          fixture.card = prompt;
          return route.fulfill({ json: { ...intent, view: prompt } });
        }
        assert.deepEqual(intent.action, { kind: "play", movement });
        fixture.card = accepted;
        return route.fulfill({ json: { ...intent, view: accepted } });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      if (viewport) await button(page, "Reveal answer").click();
      const heading = page.getByRole("heading", { name: `${label}`, exact: true });
      const shown = button(page, "Play shown move").and(page.locator(":enabled"));
      await heading.waitFor();
      await shown.waitFor();
      const [control, board] = await Promise.all([shown.boundingBox(), page.locator("cg-board").boundingBox()]);
      const from = movement.slice(0, 2);
      const to = movement.slice(2, 4);
      await page.evaluate(({ from, to }) => {
        window.openingFrames = [];
        const startRank = 8 - Number(from[1]);
        const endRank = 8 - Number(to[1]);
        const sample = () => {
          const board = document.querySelector("cg-board");
          const pawn = Array.from(board.querySelectorAll("piece")).find(piece => piece.cgPiece === "white pawn" && piece.cgKey === to);
          if (pawn) {
            const boardBounds = board.getBoundingClientRect();
            const distance = new DOMMatrix(getComputedStyle(pawn).transform).m42 / (boardBounds.width / 8);
            if (distance > Math.min(startRank, endRank) + .01 && distance < Math.max(startRank, endRank) - .01) {
              const heading = document.querySelector("h2");
              const bounds = heading.getBoundingClientRect();
              const pawnBounds = pawn.getBoundingClientRect();
              const headingHit = document.elementFromPoint((bounds.left + bounds.right) / 2, (bounds.top + bounds.bottom) / 2);
              window.openingFrames.push({
                label: heading.textContent,
                visible: bounds.top >= 0 && bounds.bottom <= visualViewport.height && heading.contains(headingHit),
                pawnVisible: pawnBounds.top >= 0 && pawnBounds.bottom <= visualViewport.height,
                clearOfSquares: bounds.bottom <= boardBounds.top,
                clearOfPawn: bounds.bottom <= pawnBounds.top || bounds.top >= pawnBounds.bottom,
                boardTop: boardBounds.top + scrollY,
              });
            }
          }
          window.openingFrame = requestAnimationFrame(sample);
        };
        sample();
      }, { from, to });
      await shown.click();
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await button(page, "Leave line").and(page.locator(":enabled")).waitFor();
      const frames = await page.evaluate(() => {
        cancelAnimationFrame(window.openingFrame);
        return window.openingFrames;
      });
      assert.ok(frames.length, `Observe the pawn between ${from} and ${to}`);
      assert.ok(frames.every(({ label: shownLabel }) => shownLabel === `${label}`), JSON.stringify(frames));
      if (viewport) {
        assert.ok(frames.every(({ visible, pawnVisible, clearOfPawn }) => visible && pawnVisible && clearOfPawn), JSON.stringify(frames));
        assert.ok(frames.every(({ clearOfSquares }) => clearOfSquares), "The heading stays above the board");
        assert.ok(frames.every(({ boardTop }) => boardTop === frames[0].boardTop), "The receipt does not move the board");
        assert.ok(control.y >= board.y + board.height, "The correction button follows the board");
      }
      assert.ok(await heading.isVisible());
      const commands = viewport ? ["reveal", "play", "advance"] : ["play", "advance"];
      assert.deepEqual(writes.map(([, intent]) => intent.action.kind), commands, "Advance uses the accepted revision");
      await button(page, "Leave line").click();
      await page.getByRole("heading", { name: "Opening line", exact: true }).waitFor();
      await page.getByText("Play as White", { exact: true }).waitFor();
      assert.equal(await heading.count(), 0, "A new run cannot inherit the last run's label");
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      assert.deepEqual(writes.map(([path, intent]) => intent.action?.kind ?? path), [...commands, "leave", "/api/study/next"]);
    });
  }, viewport]),
  ...[
    ["opening_heading_portrait_320", { width: 320, height: 568 }, "Caro-Kann"],
    ["opening_heading_portrait_360", { width: 360, height: 640 }, "Caro-Kann"],
    ["opening_heading_short_iphone", { width: 393, height: 640 }, "Gustafsson's Aggressive 1.e4 · Latvian Gambit 1.e4 e5 2.Nf3",
      { resizedViewport: { width: 393, height: 580 } }],
    ["opening_heading_landscape", { width: 844, height: 390 }, "Gustafsson's Aggressive 1.e4 · Latvian Gambit 1.e4 e5 2.Nf3"],
    ["opening_game_cue_portrait_320", { width: 320, height: 568 }, "Caro-Kann", { showGameCue: true }],
    ["opening_long_heading_portrait", { width: 320, height: 568 },
      "Caro-Kann Advance Variation with the early h-pawn, queenside knight setup and the main line following the bishop trade"],
    ["opening_maximum_heading_portrait", { width: 320, height: 568 }, "W".repeat(160)],
  ].map(([name, viewport, label, { resizedViewport, showGameCue } = {}]) => [
    name,
    async (browser, surface) => {
      const board = new Chess();
      play(board, "e2e4");
      const card = { ...openingCard(board.fen(), showGameCue ? "teach" : "scheduled"), color: "black" };
      card.opening.repertoire_label = label;
      card.opening.prompts = 1;
      const movement = "c7c6";
      if (showGameCue) {
        card.attempt = card.opening.run = 8;
        card.opening.guide = movement;
      }
      const cue = Promise.withResolvers();
      const reply = { ...card, fen: play(board, movement).after, legal: [],
        opening: { ...card.opening, revision: 1, phase: "complete", role: null, guide: undefined, assessment: 22,
          feedback: { before: card.fen, correct: true, moves: [movement], shown: null, rating: "Good" } } };
      const previous = openingCard(new Chess().fen());
      const afterE4 = new Chess(previous.fen);
      play(afterE4, "e2e4");
      const completed = { ...previous, fen: afterE4.fen(), legal: [],
        opening: { ...previous.opening, prompts: 1, revision: 1, phase: "complete", role: null, assessment: 21,
          feedback: { before: previous.fen, correct: true, moves: ["e2e4"], shown: null, rating: "Good" } } };
      let handedOff = false;
      const fixture = {
        card: showGameCue ? completed : card,
        openingLabel: route => route.fulfill({ json: label }),
        departure: async route => {
          if (new URL(route.request().url()).searchParams.get("run") !== "8") {
            return route.fulfill({ body: "null", contentType: "application/json" });
          }
          await cue.promise;
          return route.fulfill({ json: { day: "2026-11-24", movement: "e7e5" } });
        },
        posts: {
          "/api/study/next": route => {
            const successor = showGameCue && !handedOff ? card : null;
            handedOff = true;
            return route.fulfill({ json: successor });
          },
          "/api/study/opening-line": (route, intent) => {
            if (intent.action.kind === "leave") return route.fulfill({ json: { ...intent, view: null } });
            assert.deepEqual(intent.action, { kind: "play", movement });
            return route.fulfill({ json: { ...intent, view: reply } });
          },
        },
      };
      await mounted(browser, surface, fixture, async ({ page, writes }) => {
        const heading = page.getByRole("heading", { name: `${label}`, exact: true });
        await button(page, showGameCue ? "Leave line" : "Reveal answer").and(page.locator(":enabled")).waitFor();
        await heading.waitFor();
        await boardMatches(page, new Chess(card.fen));
        await assertStudyBoardFits(page);
        if (resizedViewport) {
          await page.setViewportSize(resizedViewport);
          await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
          await assertStudyBoardFits(page);
        }
        if (showGameCue) {
          await status(page, "Practiced e4").waitFor();
          const beforeCue = await assertStudyBoardFits(page);
          cue.resolve();
          await page.getByText("You played e5 here in your November 24, 2026 game.").waitFor();
          assert.deepEqual(await assertStudyBoardFits(page), beforeCue, "A late game cue leaves the board and coordinates in place");
        }
        const [headingBox, boardBox, view] = await Promise.all([
          heading.boundingBox(), page.locator("cg-board").boundingBox(),
          page.evaluate(() => ({ width: visualViewport.width, height: visualViewport.height, scrollY })),
        ]);
        const withinView = box => box && box.x >= 0 && box.y >= 0 &&
          box.x + box.width <= view.width && box.y + box.height <= view.height;
        if (label === "Caro-Kann" && !showGameCue) assert.equal(view.scrollY, 0, "A standard heading fits the top of the page");
        assert.ok(withinView(boardBox), JSON.stringify({ boardBox, view }));
        assert.ok(withinView(headingBox), JSON.stringify({ headingBox, view }));
        const helpBox = await page.getByText("Looking for a game miss?", { exact: true }).boundingBox();
        assert.ok(helpBox && helpBox.y >= boardBox.y + boardBox.height, "Optional help follows the board in a compact viewport");
        assert.ok(headingBox.y + headingBox.height <= boardBox.y, "The single repertoire heading precedes its board");
        assert.equal(await heading.count(), 1);
        // Tap c7 and c6 in the measured viewport without Playwright auto-scrolling.
        const x = boardBox.x + 5.5 * boardBox.width / 8;
        await page.touchscreen.tap(x, boardBox.y + 6.5 * boardBox.height / 8);
        await page.touchscreen.tap(x, boardBox.y + 5.5 * boardBox.height / 8);
        await status(page, "Good").waitFor();
        await assertStudyBoardFits(page);
        assert.equal(writes.find(([, intent]) => intent.action?.kind === "play")?.[1]?.action?.movement, movement);
        assert.equal(await page.evaluate(() => scrollY), view.scrollY, "The ready board accepts a move without additional scrolling");
      });
    },
    viewport,
  ]),
  ...[
    ["study_tactic_board_short_iphone", { width: 393, height: 640 }],
    ["study_tactic_board_short_landscape", { width: 667, height: 320 }],
    ["study_tactic_board_short_window", { width: 460, height: 420 }],
    ["study_tactic_after_opening_short_landscape", { width: 667, height: 320 }, true],
    ["study_tactic_after_opening_short_window", { width: 460, height: 420 }, true],
  ].map(([name, viewport, fromOpening]) => [name, async (browser, surface) => {
    const card = single();
    const previous = openingCard(new Chess().fen());
    const afterE4 = new Chess(previous.fen);
    play(afterE4, "e2e4");
    const completed = { ...previous, fen: afterE4.fen(), legal: [],
      opening: { ...previous.opening, prompts: 1, revision: 1, phase: "complete", role: null, assessment: 21,
        feedback: { before: previous.fen, correct: true, moves: ["e2e4"], shown: null, rating: "Good" } } };
    await mounted(browser, surface, { card: fromOpening ? completed : card, posts: {
      "/api/study/opening-line": (route, intent) => route.fulfill({ json: { ...intent, view: null } }),
      "/api/study/next": route => route.fulfill({ json: card }),
      "/api/study/answer": route => route.fulfill({ json: singleResult() }),
    } }, async ({ page, writes }) => {
      await boardMatches(page, new Chess(card.fen));
      if (fromOpening) await status(page, "Practiced e4").waitFor();
      await assertStudyBoardFits(page);
      await button(page, "Reveal answer").tap();
      await status(page, "Again").waitFor();
      await assertStudyBoardFits(page);
      const handoff = fromOpening ? ["/api/study/opening-line", "/api/study/next"] : [];
      assert.deepEqual(writes.map(([path]) => path), [...handoff, "/api/study/answer"]);
    });
  }, viewport]),
  ...[
    ["opening", { width: 393, height: 640 }],
    ["tactic", { width: 393, height: 640 }],
    ["opening", { width: 460, height: 420 }, "_short_window"],
    ["opening", { width: 844, height: 390 }, "_landscape"],
  ].map(([kind, viewport, shortViewport]) => [`study_${kind}_board_with_add_more${shortViewport ?? ""}`, async (browser, surface) => {
    const game = new Chess();
    const card = kind === "opening" ? openingCard(game.fen()) : single();
    await mounted(browser, surface, { card }, async ({ page, writes }) => {
      await boardMatches(page, new Chess(card.fen));
      const addMore = button(page, "Add more").and(page.locator(":enabled"));
      await addMore.waitFor();
      const closed = await assertStudyBoardFits(page);
      const initialScroll = await page.evaluate(() => scrollY);
      await addMore.tap();
      const form = page.getByRole("form", { name: "Add cards for today" });
      const input = form.getByLabel("Extra cards today");
      await input.waitFor();
      await page.waitForFunction(previousWidth => document.querySelector("cg-board").getBoundingClientRect().width <
        previousWidth, closed[0].width);
      if (shortViewport) {
        await page.waitForFunction(() => document.querySelector(".study-board").getBoundingClientRect().bottom <=
          visualViewport.height);
        assert.ok(await page.evaluate(before => scrollY > before, initialScroll), "Only the shorter viewport scrolls to fit the form and board");
      }
      await assertStudyBoardFits(page);
      const submit = button(page, "Add cards");
      await submit.and(page.locator(":enabled")).waitFor();
      const formBox = await form.boundingBox();
      assert.ok(formBox.y >= 0 && formBox.y + formBox.height <= viewport.height, "The add-cards form fits above the board");
      if (!shortViewport) {
        assert.equal(await page.evaluate(() => scrollY), initialScroll, "Fitting the form and board needs no scroll on this phone");
        await input.focus();
        await input.fill("2");
        await page.setViewportSize({ width: 393, height: 450 });
        await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
        assert.equal(await input.evaluate(element => document.activeElement === element), true, "A keyboard-sized viewport preserves focus");
        assert.equal(await page.evaluate(() => scrollY), initialScroll, "Board alignment does not scroll a focused field away");
        assert.equal(await input.inputValue(), "2");
        await page.setViewportSize(viewport);
      }
      await addMore.tap();
      await form.waitFor({ state: "detached" });
      await page.waitForFunction(previousWidth => document.querySelector("cg-board").getBoundingClientRect().width ===
        previousWidth, closed[0].width);
      await assertStudyBoardFits(page);
      assert.deepEqual(writes, []);
    });
  }, viewport]),
  ["opening_game_help_keeps_manual_scroll_on_resize", async (browser, surface) => {
    const card = openingCard(new Chess().fen());
    await mounted(browser, surface, { card }, async ({ page, writes }) => {
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await boardMatches(page, new Chess(card.fen));
      await assertStudyBoardFits(page);
      await page.getByText("Looking for a game miss?", { exact: true }).tap();
      const help = page.getByText(/once the repertoire answer is visible/);
      await help.waitFor();
      await page.evaluate(() => window.scrollTo({ top: document.documentElement.scrollHeight, behavior: "instant" }));
      const before = await page.evaluate(() => ({ y: scrollY, boardTop: document.querySelector(".study-board").getBoundingClientRect().top }));
      assert.ok(before.y > 0 && before.boardTop < 0, JSON.stringify(before));
      await page.setViewportSize({ width: 667, height: 330 });
      await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
      const after = await page.evaluate(() => ({ y: scrollY, max: document.documentElement.scrollHeight - innerHeight }));
      // The browser can clamp to the 10 px taller viewport before the board grows.
      assert.ok(after.y >= Math.min(before.y - 10, after.max) - 1, JSON.stringify({ before, after }));
      const textBox = await help.boundingBox();
      assert.ok(textBox.y >= 0 && textBox.y + textBox.height <= 330, "Previously visible help stays on-screen after resizing");
      assert.deepEqual(writes, []);
    });
  }, { width: 667, height: 320 }],
  ["opening_navigation_keeps_manual_scroll_on_resize", async (browser, surface) => {
    const card = openingCard(new Chess().fen());
    await mounted(browser, surface, { card }, async ({ page, writes }) => {
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await boardMatches(page, new Chess(card.fen));
      await assertStudyBoardFits(page);
      assert.ok(await page.evaluate(() => scrollY) > 0, "The initial board needs room below the heading");
      await page.evaluate(() => window.scrollTo({ top: 0, behavior: "instant" }));
      await page.setViewportSize({ width: 667, height: 310 });
      await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
      assert.equal(await page.evaluate(() => scrollY), 0, "Resizing preserves the navigation the user scrolled back to");
      assert.deepEqual(writes, []);
    });
  }, { width: 667, height: 320 }],
  ...["play", "advance", "current", "current_unlabelled"].map(expiry => [`opening_changed_${expiry}`, async (browser, surface) => {
    const route = { fen: new Chess().fen(), moves: ["e2e4", "c7c6"] };
    const card = openingCard(route.fen, "recall");
    const accepted = openingSuccess(card, route);
    const changed = { ...card, legal: [],
      opening: { ...card.opening, revision: expiry === "play" ? 1 : 2, phase: "changed", role: null } };
    const unlabelled = expiry === "current_unlabelled";
    if (unlabelled) delete changed.opening.repertoire_label;
    const passive = expiry === "current" || unlabelled;
    const playInMotion = Promise.withResolvers();
    const fixture = { card: passive ? accepted : card,
      openingLabel: unlabelled ? read => read.fulfill({ json: null }) : undefined, posts: { "/api/study/opening-line": async (intercepted, intent) => {
      if (passive) {
        assert.equal(intent.action.kind, "advance");
        await playInMotion.promise;
        fixture.card = changed;
        return intercepted.fulfill({ status: 409, json: { code: "stale_attempt", error: "Opening work changed" } });
      }
      if (expiry === "play") await playInMotion.promise;
      const view = expiry === "advance" && intent.action.kind === "play" ? accepted : changed;
      fixture.card = view;
      return intercepted.fulfill({ json: { ...intent, view } });
    } } };
    await mounted(browser, surface, fixture, async ({ page, writes, reads }) => {
      if (passive) await boardMatches(page, position(route));
      else await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await page.evaluate(() => {
        window.openingRestoration = [];
        const sample = () => {
          const board = document.querySelector("cg-board");
          const pawn = board && Array.from(board.querySelectorAll("piece"))
            .find(piece => piece.cgPiece === "white pawn" && piece.cgKey === "e2");
          const next = Array.from(document.querySelectorAll("button")).find(button => button.textContent === "Next card");
          if (pawn && next) {
            const y = new DOMMatrix(getComputedStyle(pawn).transform).m42 / (board.getBoundingClientRect().width / 8);
            if (y > 4.01 && y < 5.99) window.openingRestoration.push(next.disabled);
          }
          window.openingFrame = requestAnimationFrame(sample);
        };
        sample();
      });
      if (passive) playInMotion.resolve();
      else await move(page, "e2e4");
      if (expiry === "play") {
        try {
          await page.waitForFunction(() => {
            const board = document.querySelector("cg-board");
            const pawn = Array.from(board.querySelectorAll("piece"))
              .find(piece => piece.cgPiece === "white pawn" && piece.cgKey === "e4");
            if (!pawn) return false;
            const y = new DOMMatrix(getComputedStyle(pawn).transform).m42 / (board.getBoundingClientRect().width / 8);
            return y > 4.01 && y < 5.99;
          });
        } finally {
          playInMotion.resolve();
        }
      }
      await page.getByText("Opening work changed. Continue to the next card.", { exact: true }).waitFor();
      await page.waitForFunction(() => window.openingRestoration.length > 0);
      await button(page, "Next card").and(page.locator(":enabled")).waitFor();
      const restoration = await page.evaluate(() => {
        cancelAnimationFrame(window.openingFrame);
        return window.openingRestoration;
      });
      assert.ok(restoration.every(Boolean), "Next must stay disabled while the pawn is moving");
      await boardMatches(page, new Chess(route.fen));
      if (unlabelled) {
        assert.equal(await page.getByRole("heading", { name: "Opening line", exact: true }).count(), 1);
        assert.equal(await page.getByText("Play as White", { exact: true }).count(), 1);
        assert.equal(await button(page, "Reveal answer").count(), 0);
      }
      const commands = passive ? ["advance"] : expiry === "play" ? ["play"] : ["play", "advance"];
      assert.deepEqual(writes.map(([, intent]) => intent.action.kind), commands);
      assert.equal(reads.filter(url => url === "/api/study").length, passive ? 2 : 1);
      await page.reload();
      await button(page, "Next card").and(page.locator(":enabled")).waitFor();
      assert.deepEqual(writes.map(([, intent]) => intent.action.kind), commands, "Reload keeps the Changed receipt settled");
    });
  }]),
  ...["same_changed", "same_empty", "replaced_current", "replaced_empty"].map(scenario =>
    [`study_edit_return_${scenario}`, async (browser, surface) => {
      if (surface.mobile) return;
      const replaced = scenario.startsWith("replaced");
      const hasCurrent = !scenario.endsWith("empty");
      const asynchronous = scenario === "same_empty";
      const activeDataset = replaced ? "replacement-edit-return-dataset" : dataset;
      const fen = new Chess().fen();
      const card = openingCard(fen, "teach");
      const editCard = "a".repeat(64);
      Object.assign(card.opening, { guide: "e2e4", edit_card: editCard });
      const line = { kind: "editable", id: "edited-line", dataset, revision: 3,
        name: "Saved line", color: "white", route: { fen, moves: ["e2e4"] }, start_at: 0, ply: 0 };
      const edited = { kind: "replace_reply", dataset, line_id: line.id, revision: line.revision, ply: 0, movement: "d2d4" };
      const current = replaced ? { ...single(), dataset: activeDataset } : { ...card, legal: [],
        opening: { run: card.opening.run, repertoire_label: card.opening.repertoire_label,
          revision: 1, phase: "changed", index: 0, prompts: 2, role: null, assessment: null, feedback: null } };
      const saveAccepted = Promise.withResolvers();
      const releaseReceipt = Promise.withResolvers();
      const firstStatus = Promise.withResolvers();
      const editJob = "c".repeat(64);
      const receipt = { id: line.id, revision: 4, requeued: 0 };
      let published = false;
      const fixture = { card, counts: route => route.fulfill({ json: {
        dataset: fixture.contextDataset ?? dataset, day: "2026-12-01", new: 0, reviews: 0, preparing: false,
      } }), gets: {
        "/api/openings/edit": route => {
          assert.deepEqual(Object.fromEntries(new URL(route.request().url()).searchParams), { dataset, card: editCard });
          return route.fulfill({ json: line });
        },
        ...(asynchronous ? { "/api/openings/edit/status": route => {
          assert.deepEqual(Object.fromEntries(new URL(route.request().url()).searchParams), { dataset, command: editJob });
          firstStatus.resolve();
          return route.fulfill({ json: published ? { kind: "saved", receipt } : { kind: "pending" } });
        } } : {}),
      }, posts: {
        "/api/openings/edit": async route => {
          saveAccepted.resolve();
          await releaseReceipt.promise;
          return asynchronous ? route.fulfill({ status: 202, json: { kind: "pending", command: editJob } })
            : route.fulfill({ json: receipt });
        },
        "/api/study/opening-line": (route, intent) => {
          fixture.card = null;
          return route.fulfill({ json: { ...intent, view: null } });
        },
        "/api/study/next": route => route.fulfill({ json: null }),
      } };
      await mounted(browser, surface, fixture, async ({ page, writes }) => {
        const openEditor = button(page, "Edit repertoire move");
        if (asynchronous) {
          await openEditor.and(page.locator(":enabled")).waitFor();
          await openEditor.press("Enter");
        } else {
          await openEditor.click();
        }
        await page.getByLabel("Line moves").fill("1. d4");
        const save = button(page, "Save and return to Study");
        if (asynchronous) await save.press("Enter");
        else await save.click();
        await saveAccepted.promise;
        const journal = () => page.evaluate(dataset => localStorage.getItem("tempo-line-edit:" + dataset), dataset);
        const command = JSON.parse(await journal()).command;
        assert.match(command.request, /^[a-f0-9-]{36}$/);
        assert.deepEqual(command, { ...edited, request: command.request });
        // The save was accepted in its addressed dataset before the response
        // reached the browser. A replacement can already serve Current.
        fixture.contextDataset = activeDataset;
        fixture.card = hasCurrent ? current : null;
        releaseReceipt.resolve();
        const saved = ["/api/openings/edit", command];
        const next = ["/api/study/next", { dataset: activeDataset, after: null }];
        if (asynchronous) {
          await firstStatus.promise;
          await status(page, "Saving the repertoire…").waitFor();
          assert.deepEqual(writes, [saved], "Admission cannot return to Study before the final receipt");
          assert.deepEqual(JSON.parse(await journal()).command, command);
          published = true;
        }
        if (replaced) {
          const stopped = page.getByRole("alert").filter({ hasText: "The edited dataset is no longer active." });
          const opened = hasCurrent ? button(page, "Reveal answer").and(page.locator(":enabled"))
            : status(page, "No study cards are ready now.");
          await stopped.or(opened).waitFor();
          assert.equal(await page.locator("cg-board").count(), 0);
          assert.deepEqual(writes, [saved]);
          assert.equal(await stopped.count(), 1);
          assert.equal(await journal(), null);
          await page.getByRole("navigation", { name: "Main navigation" }).getByRole("button", { name: "Study" }).click();
          await opened.waitFor();
          assert.deepEqual(writes, [saved, ...(hasCurrent ? [] : [next])]);
        } else {
          await status(page, "No study cards are ready now.").waitFor();
          await status(page, "Repertoire move saved.").waitFor();
          const leave = ["/api/study/opening-line", { dataset, run: 7, revision: 1, action: { kind: "leave" } }];
          assert.deepEqual(writes, [saved, ...(hasCurrent ? [leave] : []), next]);
          assert.equal(await journal(), null);
        }
      });
    }]),
  ["study_edit_cancel_after_prior_save", async (browser, surface) => {
    if (surface.mobile) return;
    for (const title of ["Authored line title", "Renamed title", undefined]) {
      const fen = new Chess().fen();
      const teach = (run, editCard) => {
        const card = { ...openingCard(fen, "teach"), attempt: run, title };
        Object.assign(card.opening, { run, guide: "e2e4", edit_card: editCard });
        return card;
      };
      const changed = card => ({ ...card, legal: [],
        opening: { run: card.opening.run, repertoire_label: card.opening.repertoire_label,
          revision: 1, phase: "changed", index: 0, prompts: 2, role: null, assessment: null, feedback: null } });
      const first = teach(7, "a".repeat(64));
      const second = teach(8, "b".repeat(64));
      const edited = { kind: "replace_reply", dataset, line_id: "line-7", revision: 3, ply: 0, movement: "d2d4" };
      const leave = run => ["/api/study/opening-line", { dataset, run, revision: 1, action: { kind: "leave" } }];
      const next = ["/api/study/next", { dataset, after: null }];
      let nextCalls = 0;
      const fixture = { card: first, gets: {
        "/api/openings/edit": route => {
          const { opening } = fixture.card;
          assert.deepEqual(Object.fromEntries(new URL(route.request().url()).searchParams),
            { dataset, card: opening.edit_card });
          return route.fulfill({ json: { kind: "editable", id: `line-${opening.run}`, dataset,
            revision: 3, name: `Saved line ${opening.run}`, color: "white",
            route: { fen, moves: ["e2e4"] }, start_at: 0, ply: 0 } });
        },
      }, posts: {
        "/api/openings/edit": route => {
          fixture.card = changed(first);
          return route.fulfill({ json: { id: "line-7", revision: 4, requeued: 0 } });
        },
        "/api/study/opening-line": (route, intent) => {
          fixture.card = null;
          return route.fulfill({ json: { ...intent, view: null } });
        },
        "/api/study/next": route => {
          fixture.card = ++nextCalls === 1 ? second : single();
          return route.fulfill({ json: fixture.card });
        },
      } };
      await mounted(browser, surface, fixture, async ({ page, writes }) => {
        await button(page, "Edit repertoire move").click();
        await page.getByLabel("Line moves").fill("1. d4");
        await button(page, "Save and return to Study").click();
        const notice = status(page, "Repertoire move saved.");
        await notice.waitFor();
        const request = writes[0][1].request;
        assert.match(request, /^[a-f0-9-]{36}$/);
        const saved = ["/api/openings/edit", { ...edited, request }];
        await button(page, "Edit repertoire move").click();
        assert.deepEqual(writes, [saved, leave(7), next]);
        await page.getByRole("heading", { name: "Saved line 8" }).waitFor();
        fixture.card = changed(second);
        await button(page, "Cancel").click();
        const nextCard = button(page, "Next card").and(page.locator(":enabled"));
        await nextCard.or(button(page, "Reveal answer")).waitFor();
        assert.deepEqual(writes, [saved, leave(7), next], "Cancel cannot replay the first edit's return");
        assert.equal(await notice.count(), 0);
        await page.getByText("Opening work changed. Continue to the next card.", { exact: true }).waitFor();
        await nextCard.click();
        await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
        assert.deepEqual(writes, [saved, leave(7), next, leave(8), next]);
      });
    }
  }],
  ["opening_changed_rejects_feedback", async (browser, surface) => {
    const route = { fen: new Chess().fen(), moves: ["e2e4", "c7c6"] };
    const accepted = openingSuccess(openingCard(route.fen, "recall"), route);
    const card = { ...accepted, opening: { ...accepted.opening, phase: "changed", repertoire_label: undefined } };
    await mounted(browser, surface, { card }, async ({ page, writes }) => {
      await page.getByRole("alert").filter({ hasText: "The opening exercise reply was incomplete" }).waitFor();
      assert.equal(await page.locator("cg-board").count(), 0);
      assert.deepEqual(writes, []);
    });
  }],
  ["opening_hidden_and_overlay", async (browser, surface) => {
    const route = { fen: new Chess().fen(), moves: ["e2e4", "c7c6"] };
    const card = openingCard(route.fen, "replay");
    const accepted = openingSuccess(card, route);
    const next = { ...card, fen: accepted.fen, legal: legal(accepted.fen),
      opening: { ...card.opening, revision: 2, index: 1, role: "scheduled" } };
    const go = Promise.withResolvers();
    const delivered = Promise.withResolvers();
    const fixture = { card, posts: { "/api/study/opening-line": async (intercepted, intent) => {
      if (intent.action.kind === "advance") return intercepted.fulfill({ json: { ...intent, view: next } });
      await go.promise;
      await intercepted.fulfill({ json: { ...intent, view: accepted } });
      delivered.resolve();
    } } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await page.getByRole("heading", { name: "Test repertoire" }).waitFor();
      await button(page, "Capture").click();
      await page.getByRole("dialog").waitFor();
      go.resolve();
      await delivered.promise;
      await page.evaluate(() => {
        Object.defineProperty(document, "hidden", { configurable: true, value: true });
        document.dispatchEvent(new Event("visibilitychange"));
      });
      await button(page, "Close").click();
      await page.waitForTimeout(350);
      assert.deepEqual(writes.map(([, intent]) => intent.action.kind), ["replay"]);
      await boardMatches(page, new Chess());
      await page.evaluate(() => {
        delete document.hidden;
        document.dispatchEvent(new Event("visibilitychange"));
      });
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await boardMatches(page, position(route));
      assert.deepEqual(writes.map(([, intent]) => intent.action.kind), ["replay", "advance"]);
    });
  }],
  ["opening_two_black_repertoires", async (browser, surface) => {
    const starting = new Chess();
    const fen = play(starting, "e2e4").after;
    const repertoires = ["Caro-Kann", "E45"].map((label, index) => ({
      ...openingCard(fen), color: "black", attempt: 7 + index,
      opening: { ...openingCard(fen).opening, run: 7 + index, prompts: 1, repertoire_label: label,
        arrival: { fen: new Chess().fen(), moves: ["e2e4"] } },
    }));
    const answers = ["c7c6", "e7e6"];
    const fixture = { card: repertoires[0],
      openingLabel: (route, run) => route.fulfill({ json: repertoires[run - 7].opening.repertoire_label }), posts: {
      "/api/study/next": route => route.fulfill({ json: repertoires[1] }),
      "/api/study/opening-line": (route, intent) => {
        if (intent.action.kind === "leave") return route.fulfill({ json: { ...intent, view: null } });
        const index = intent.run - 7;
        const card = repertoires[index];
        assert.deepEqual(intent.action, { kind: "play", movement: answers[index] });
        const view = { ...card, legal: [], fen: play(new Chess(fen), answers[index]).after,
          opening: { ...card.opening, arrival: undefined, revision: 1, phase: "complete", role: null, assessment: 22 + index,
            feedback: { before: fen, correct: true, moves: [answers[index]], shown: null, rating: "Good" } } };
        return route.fulfill({ json: { ...intent, view } });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      for (const [index, card] of repertoires.entries()) {
        const heading = page.getByRole("heading", { name: card.opening.repertoire_label, exact: true });
        await heading.waitFor();
        await page.getByText("Play as Black", { exact: true }).waitFor();
        if (index) await status(page, "Next opening move").waitFor();
        assert.equal(await page.getByRole("heading", { name: "Authored line title" }).count(), 0);
        await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
        await boardMatches(page, new Chess(fen));
        await move(page, answers[index], "black");
        await status(page, "Good").waitFor();
        assert.ok(await heading.isVisible());
      }
      assert.deepEqual(writes.filter(([, intent]) => intent.action?.kind === "play")
        .map(([, intent]) => [intent.run, intent.action.movement]), [[7, "c7c6"], [8, "e7e6"]]);
    });
  }],
  ["opening_run_replacement", async (browser, surface) => {
    const route = { fen: new Chess().fen(), moves: ["e2e4", "c7c6"] };
    const card = openingCard(route.fen);
    delete card.opening.repertoire_label;
    const accepted = openingSuccess(card, route);
    const firstLabel = Promise.withResolvers();
    const releaseLabel = Promise.withResolvers();
    const fixture = { card, delayMs: 500, openTactics: true, openingLabel: async (request, run) => {
      assert.equal(run, 7, "The named replacement needs no label lookup");
      firstLabel.resolve();
      await releaseLabel.promise;
      return request.fulfill({ json: "Old repertoire" }).catch(() => {});
    }, posts: { "/api/study/opening-line": async (intercepted, intent) => {
      assert.equal(intent.action.kind, "play");
      await intercepted.fulfill({ json: { ...intent, view: accepted } });
    } } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await Promise.race([
        firstLabel.promise,
        page.waitForTimeout(5000).then(() => assert.fail("The unnamed predecessor must request its label")),
      ]);
      try {
        await Promise.all([
          page.waitForResponse(reply => reply.url().endsWith("/api/study/opening-line") &&
            reply.request().postDataJSON()?.action?.kind === "play", { timeout: 5000 }),
          move(page, "e2e4"),
        ]);
        await page.getByText("Playing the line", { exact: true }).waitFor();
        fixture.card = { ...card, attempt: 8, opening: { ...card.opening, run: 8, repertoire_label: "Replacement" } };
        await button(page, "Tactics").click();
        await button(page, "Study").click();
        await page.getByRole("heading", { name: "Replacement" }).waitFor();
      } finally {
        releaseLabel.resolve();
      }
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await page.waitForTimeout(800);
      await boardMatches(page, new Chess());
      assert.equal(await page.getByRole("heading", { name: "Old repertoire" }).count(), 0);
      assert.deepEqual(writes.map(([, intent]) => intent.action.kind), ["play"]);
    });
  }],
  ["opening_terminal_leave", async (browser, surface) => {
    const card = openingCard(new Chess().fen());
    const fixture = { card, posts: { "/api/study/opening-line": (route, intent) => {
      assert.equal(intent.action.kind, "leave");
      return route.fulfill({ status: 409, json: { code: "stale_attempt", error: "Stale opening run" } });
    } } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      const current = page.waitForResponse(response => response.url().endsWith("/api/study") && response.request().method() === "GET");
      await button(page, "Leave line").click();
      await current;
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      assert.equal(writes.length, 1);
      await page.reload();
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      assert.equal(writes.length, 1, "A rejected Leave clears its pending command without creating a handoff");
    });
  }],
  ["opening_terminal_same_revision", async (browser, surface) => {
    const card = openingCard(new Chess().fen());
    const fixture = { card, posts: { "/api/study/opening-line": route =>
      route.fulfill({ status: 409, json: { code: "illegal_move", error: "Illegal move" } }),
    } };
    await mounted(browser, surface, fixture, async ({ page, writes, reads }) => {
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      const refreshed = page.waitForRequest(request => request.url().endsWith("/api/study") && request.method() === "GET");
      await move(page, "e2e4");
      await refreshed;
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await boardMatches(page, new Chess());
      assert.equal(writes.length, 1);
      assert.equal(reads.filter(url => url === "/api/study").length, 2);
    });
  }],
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
      await button(page, "Check again").waitFor();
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
  ...["failed", "held"].map(kind => [`tactics_saved_play_${kind}_leaves_browsing_and_replay_available`, async (browser, surface) => {
    const revision = "feedback-v1";
    const key = ["tactics", dataset, "move", 12, 0, "reveal"];
    const intent = { ...moveIntent(), play: 12 };
    const held = Promise.withResolvers();
    const routeStarted = Promise.withResolvers();
    let playAvailable = false;
    const fixture = { card: single(singleResult()),
      session: { dataset, play: 11, revision, theme: "hangingPiece", band: null },
      gets: {
        "/api/tactics/plays/11": async route => {
          if (playAvailable) return route.fulfill({ json: puzzle(nb4, 0, null, "first") });
          if (kind === "held") await held.promise;
          return route.fulfill({ status: 503, json: { code: "view_unavailable", error: "Saved play unavailable" } });
        },
        "/api/tactics/packs": route => route.fulfill({ json: { dataset, revision, themes: [{ key: "hangingPiece" }] } }),
        "/api/tactics/packs/hangingPiece": route => route.fulfill({ json: { revision, packs: [{ band: 1000, ceiling: 1100, done: 0 }] } }),
      }, posts: { "/api/tactics/plays/move": (route, posted) => {
        assert.deepEqual(posted, intent);
        routeStarted.resolve();
        return route.fulfill({ status: 409, json: { code: "stale_attempt" } });
      } } };
    await mounted(browser, surface, fixture, async ({ page, writes, reads }) => {
      const database = "tempo-puzzle-command-journal";
      await writeStudyJournal(page, "pending", key, { kind: "move", intent }, database);
      await button(page, "Tactics").click();
      try {
        await page.getByRole("button", { name: /^1000–1100/ }).waitFor({ timeout: 900 });
        await Promise.race([routeStarted.promise, page.waitForTimeout(850).then(() => {
          assert.fail("The sibling Move was not delivered while the addressed play was unavailable");
        })]);
        await waitForJournalAcknowledgement(page, "pending", key, database);
        assert.deepEqual(writes, [["/api/tactics/plays/move", intent]]);
        assert.equal(reads.filter(read => read === "/api/tactics/plays/11").length, 1);
      } finally {
        held.resolve();
      }
      assert.equal(JSON.parse(await page.evaluate(() => sessionStorage.getItem("tempo.tactic-pack-session"))).play, 11);
      await page.getByRole("alert").filter({ hasText: "Saved play unavailable" }).getByRole("button", { name: "Retry" }).waitFor();
      playAvailable = true;
      await button(page, "Retry").click();
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      assert.equal(reads.filter(read => read === "/api/tactics/plays/11").length, 2);
      assert.deepEqual(writes, [["/api/tactics/plays/move", intent]]);
    });
  }]),
  ["tactics_replays_only_the_current_dataset", async (browser, surface) => {
    const other = "retained-pack-dataset";
    const first = { ...moveIntent(), play: 14 };
    const second = { ...moveIntent(), dataset: other, play: 12 };
    const third = { ...second, play: 13 };
    const revision = "feedback-v1";
    let currentDataset = dataset;
    let rejectSecond = true;
    const fixture = { card: single(singleResult()), gets: {
      "/api/context": route => route.fulfill({ json: { dataset: currentDataset } }),
      "/api/tactics/packs": route => route.fulfill({ json: { dataset: currentDataset, revision, themes: [] } }),
      "/api/tactics/plays/12": route => route.fulfill({ json: {
        ...puzzle(nb4, 0, "Again", "first"), dataset: other, play: second.play,
      } }),
    }, posts: { "/api/tactics/plays/move": (route, intent) => {
      if (intent.dataset !== currentDataset || intent.play === second.play && rejectSecond) {
        return route.fulfill({ status: 409, json: { code: "stale_dataset", error: "Dataset changed during delivery" } });
      }
      if (intent.play === second.play) return route.fulfill({ json: {
        ...puzzle(nb4, 0, "Again", "first"), dataset: other, play: second.play, before_fen: nb4.fen,
      } });
      assert.ok([first.play, third.play].includes(intent.play));
      return route.fulfill({ status: 409, json: { code: "stale_attempt" } });
    } } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      const db = "tempo-puzzle-command-journal";
      const key = intent => ["tactics", intent.dataset, "move", intent.play, intent.step, "reveal"];
      const command = intent => ({ kind: "move", intent });
      for (const intent of [first, second, third]) await writeStudyJournal(page, "pending", key(intent), command(intent), db);
      await button(page, "Tactics").click();
      await waitForJournalAcknowledgement(page, "pending", key(first), db);
      assert.deepEqual(writes.map(([, intent]) => intent), [first]);
      assert.deepEqual(await readStudyJournal(page, "pending", key(second), db), command(second));

      currentDataset = other;
      await button(page, "Study").click();
      await button(page, "Tactics").click();
      await page.getByRole("alert").filter({ hasText: "Dataset changed during delivery" }).waitFor();
      assert.deepEqual(await readStudyJournal(page, "pending", key(second), db), command(second));
      assert.deepEqual(await readStudyJournal(page, "pending", key(third), db), command(third));
      assert.deepEqual(writes.map(([, intent]) => intent), [first, second]);
      await button(page, "Study").click();
      await button(page, "Tactics").click();
      await waitForJournalAcknowledgement(page, "pending", key(third), db);
      assert.deepEqual(writes.map(([, intent]) => intent), [first, second, third],
        "Reentry must park the exact stale-dataset failure while recovering other work");
      rejectSecond = false;
      await button(page, "Retry").click();
      await feedback(page, nb4, 0);
      await waitForJournalAcknowledgement(page, "pending", key(second), db);
      await waitForJournalAcknowledgement(page, "pending", key(third), db);
      assert.deepEqual(writes, [first, second, third, second].map(intent => ["/api/tactics/plays/move", intent]));
    });
  }],
  ["tactics_fences_late_saved_play_against_current_dataset", async (browser, surface) => {
    const other = "new-pack-dataset";
    const active = moveIntent();
    const sibling = { ...active, dataset: other, play: 12 };
    const allowOldPlay = Promise.withResolvers();
    let catalogs = 0;
    const revision = "feedback-v1";
    const fixture = { card: single(singleResult()),
      session: { dataset, play: active.play, revision, theme: "hangingPiece", band: null },
      gets: {
        "/api/context": route => route.fulfill({ json: { dataset: other } }),
        "/api/tactics/plays/11": async route => {
          await allowOldPlay.promise;
          return route.fulfill({ json: puzzle(nb4, 0, null, "first") });
        },
        "/api/tactics/packs": route => route.fulfill({ json: {
          dataset: ++catalogs === 1 ? dataset : other, revision, themes: [{ key: "hangingPiece" }],
        } }),
        "/api/tactics/packs/hangingPiece": route => route.fulfill({ json: {
          revision, packs: [{ band: 1000, ceiling: 1100, done: 0 }],
        } }),
      }, posts: { "/api/tactics/plays/move": (route, intent) => {
        assert.deepEqual(intent, sibling);
        return route.fulfill({ status: 409, json: { code: "stale_attempt" } });
      } } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      const db = "tempo-puzzle-command-journal";
      const key = intent => ["tactics", intent.dataset, "move", intent.play, 0, "reveal"];
      for (const intent of [active, sibling]) await writeStudyJournal(page, "pending", key(intent), { kind: "move", intent }, db);
      await button(page, "Tactics").click();
      try {
        await page.getByRole("button", { name: /^1000–1100/ }).waitFor();
        await waitForJournalAcknowledgement(page, "pending", key(sibling), db);
      } finally {
        allowOldPlay.resolve();
      }
      await page.waitForFunction(() => !JSON.parse(sessionStorage.getItem("tempo.tactic-pack-session"))?.play);
      assert.equal(await page.getByRole("heading", { name: "Lichess puzzle" }).count(), 0);
      assert.deepEqual(await readStudyJournal(page, "pending", key(active), db), { kind: "move", intent: active });
      assert.deepEqual(writes, [["/api/tactics/plays/move", sibling]]);
      assert.equal(catalogs, 2);
    });
  }],
  ["tactics_waits_for_current_context_before_replaying_a_saved_board_move", async (browser, surface) => {
    const other = "new-pack-dataset";
    const revision = "feedback-v1";
    const active = moveIntent();
    const sibling = { ...active, dataset: other, play: 12 };
    const key = intent => ["tactics", intent.dataset, "move", intent.play, 0, "reveal"];
    const command = intent => ({ kind: "move", intent });
    const database = "tempo-puzzle-command-journal";
    const releaseContext = Promise.withResolvers();
    const oldRead = Promise.withResolvers();
    let currentDataset = other;
    const fixture = { card: single(singleResult()),
      session: { dataset, revision, play: 11, theme: "hangingPiece", band: null },
      gets: {
        "/api/context": async route => {
          await releaseContext.promise;
          return route.fulfill({ json: { dataset: currentDataset } });
        },
        "/api/tactics/packs": route => route.fulfill({ json: { dataset: currentDataset, revision, themes: [] } }),
        "/api/tactics/plays/11": async route => {
          await route.fulfill({ json: puzzle(nb4, 0, null, "first") });
          oldRead.resolve();
        },
        "/api/tactics/plays/12": route => route.fulfill({ json: { ...puzzle(nb4, 0, "Again", "first"), dataset: other, play: 12 } }),
      }, posts: {
        "/api/tactics/plays/move": (route, intent) => {
          if (intent.dataset !== currentDataset) {
            return route.fulfill({ status: 409, json: { code: "stale_dataset", error: "Dataset changed" } });
          }
          return route.fulfill({ json: { ...puzzle(nb4, 0, "Again", "first"), dataset: intent.dataset,
            play: intent.play, before_fen: nb4.fen } });
        },
      } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      for (const intent of [active, sibling]) await writeStudyJournal(page, "pending", key(intent), command(intent), database);
      await button(page, "Tactics").click();
      try {
        await oldRead.promise;
        // Allow the independent addressed read and IndexedDB microtasks to finish.
        await page.waitForTimeout(150);
        assert.deepEqual(writes, [], "A saved play reply cannot authorize a journal scan before context");
      } finally {
        releaseContext.resolve();
      }
      await waitForJournalAcknowledgement(page, "pending", key(sibling), database);
      assert.deepEqual(await readStudyJournal(page, "pending", key(active), database), command(active));
      assert.deepEqual(writes, [["/api/tactics/plays/move", sibling]]);

      currentDataset = dataset;
      await button(page, "Study").click();
      await button(page, "Tactics").click();
      await waitForJournalAcknowledgement(page, "pending", key(active), database);
      assert.deepEqual(writes, [sibling, active].map(intent => ["/api/tactics/plays/move", intent]));
    });
  }],
  ["tactics_reentry_shares_an_unsettled_background_delivery", async (browser, surface) => {
    const sibling = { ...moveIntent(), play: 12 };
    const active = moveIntent();
    const database = "tempo-puzzle-command-journal";
    const key = intent => ["tactics", dataset, "move", intent.play, 0, "reveal"];
    const started = Promise.withResolvers();
    const release = Promise.withResolvers();
    const fixture = { card: single(singleResult()), pack: puzzle(nb4, 0, null, "first"),
      session: { dataset, play: 11, revision: "feedback-v1", theme: "mix", band: null },
      posts: {
        "/api/tactics/plays/move": async (route, intent) => {
          if (intent.play === sibling.play) {
            started.resolve();
            await release.promise;
          } else {
            assert.deepEqual(intent, active);
            fixture.pack = puzzle(nb4, 0, "Again", "first");
          }
          return route.fulfill({ json: { ...puzzle(nb4, 0, "Again", "first"), play: intent.play, before_fen: nb4.fen } });
        },
      } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await writeStudyJournal(page, "pending", key(sibling), { kind: "move", intent: sibling }, database);
      await button(page, "Tactics").click();
      try {
        await started.promise;
        await button(page, "Study").click();
        await button(page, "Tactics").click();
        await button(page, "Reveal answer").and(page.locator(":enabled")).click();
        await feedback(page, nb4, 0);
        assert.deepEqual(writes, [sibling, active].map(intent => ["/api/tactics/plays/move", intent]));
        assert.deepEqual(await readStudyJournal(page, "pending", key(sibling), database), { kind: "move", intent: sibling });
      } finally {
        release.resolve();
      }
      await waitForJournalAcknowledgement(page, "pending", key(sibling), database);
      await waitForJournalAcknowledgement(page, "pending", key(active), database);
      assert.deepEqual(writes, [sibling, active].map(intent => ["/api/tactics/plays/move", intent]));
    });
  }],
  ...["move", "move_before_context", "start", "start_before_context"].map(kind => [`tactics_reentry_shares_foreground_${kind}`, async (browser, surface) => {
    const moving = kind.startsWith("move");
    const slowContext = kind.endsWith("_before_context");
    const entered = Promise.withResolvers();
    const release = Promise.withResolvers();
    const reentryContext = Promise.withResolvers();
    const releaseContext = Promise.withResolvers();
    const revision = "feedback-v1";
    let contexts = 0;
    let initial;
    const fixture = { card: single(singleResult()), pack: puzzle(nb4, 0, null, "first"),
      session: moving ? { dataset, revision, play: 11, theme: "hangingPiece", band: null } : null,
      gets: {
        "/api/context": async route => {
          if (++contexts === 2) {
            reentryContext.resolve();
            if (slowContext) await releaseContext.promise;
          }
          return route.fulfill({ json: { dataset } });
        },
        "/api/tactics/packs": route => route.fulfill({ json: { dataset, revision, themes: [{ key: "hangingPiece" }] } }),
        "/api/tactics/packs/hangingPiece": route => route.fulfill({ json: {
          revision, packs: [{ band: 1000, ceiling: 1100, done: 0 }],
        } }),
        "/api/tactics/packs/hangingPiece/1000": route => route.fulfill({ json: { revision, puzzles: [
          { puzzle: "feedback-puzzle", rating: 1000, done: false, resume: false },
        ] } }),
      }, posts: {
        [moving ? "/api/tactics/plays/move" : "/api/tactics/plays"]: async (route, intent) => {
          if (moving) assert.deepEqual(intent, moveIntent());
          else assert.equal(intent.puzzle, fixture.pack.puzzle);
          initial ??= intent;
          entered.resolve();
          await release.promise;
          if (!moving) return route.fulfill({ json: fixture.pack });
          fixture.pack = puzzle(nb4, 0, "Again", "first");
          return route.fulfill({ json: { ...fixture.pack, before_fen: nb4.fen } });
        },
      } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      const database = "tempo-puzzle-command-journal";
      await button(page, "Tactics").click();
      if (moving) await button(page, "Reveal answer").click();
      else {
        await page.getByRole("button", { name: /^1000–1100/ }).click();
        await button(page, "Play next puzzle").click();
      }
      try {
        await entered.promise;
        await button(page, "Study").click();
        await button(page, "Tactics").click();
        await reentryContext.promise;
        const key = moving ? ["tactics", dataset, "move", 11, 0, "reveal"]
          : ["tactics", dataset, "start", initial.request];
        if (slowContext) {
          if (moving) {
            await button(page, "Reveal answer").and(page.locator(":disabled")).waitFor();
            await page.waitForTimeout(100);
            assert.ok(await readStudyJournal(page, "pending", key, database));
          }
          release.resolve();
          await waitForJournalAcknowledgement(page, "pending", key, database);
          if (!moving) {
            const session = await page.evaluate(() => JSON.parse(sessionStorage.getItem("tempo.tactic-pack-session")));
            assert.equal(session.play, 11);
            assert.equal(session.acceptedRequest, initial.request);
          }
        } else {
          await button(page, moving ? "Reveal answer" : "Play next puzzle").and(page.locator(":disabled")).waitFor();
          await page.waitForTimeout(150);
          assert.equal(writes.length, 1);
          assert.ok(await readStudyJournal(page, "pending", key, database));
        }
      } finally {
        release.resolve();
        releaseContext.resolve();
      }
      if (moving) await feedback(page, nb4, 0);
      else await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      assert.deepEqual(writes, [[moving ? "/api/tactics/plays/move" : "/api/tactics/plays", initial]]);
    });
  }]),
  ["tactics_refreshes_a_play_read_overlapping_move_settlement", async (browser, surface) => {
    const entered = Promise.withResolvers();
    const release = Promise.withResolvers();
    const captured = Promise.withResolvers();
    const releaseRead = Promise.withResolvers();
    let reads = 0;
    const fixture = { card: single(singleResult()), pack: puzzle(nb4, 0, null, "first"),
      session: { dataset, revision: "feedback-v1", play: 11, theme: "hangingPiece", band: null },
      gets: { "/api/tactics/plays/11": async route => {
        const snapshot = fixture.pack;
        if (++reads === 2) {
          captured.resolve();
          await releaseRead.promise;
        }
        return route.fulfill({ json: snapshot });
      } },
      posts: { "/api/tactics/plays/move": async (route, intent) => {
        assert.deepEqual(intent, moveIntent());
        entered.resolve();
        await release.promise;
        fixture.pack = puzzle(nb4, 0, "Again", "first");
        return route.fulfill({ json: { ...fixture.pack, before_fen: nb4.fen } });
      } },
    };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await button(page, "Tactics").click();
      await button(page, "Reveal answer").click();
      await entered.promise;
      await button(page, "Study").click();
      await button(page, "Tactics").click();
      try {
        await captured.promise;
        release.resolve();
        await waitForJournalAcknowledgement(page, "pending", ["tactics", dataset, "move", 11, 0, "reveal"],
          "tempo-puzzle-command-journal");
      } finally {
        releaseRead.resolve();
        release.resolve();
      }
      await feedback(page, nb4, 0);
      assert.deepEqual(writes, [["/api/tactics/plays/move", moveIntent()]]);
      assert.equal(reads, 3);
    });
  }],
  ...["resume_read", "start_reply", "start_refresh_retry", "fresh_practice_start", "fresh_practice_start_without_move", "start_conflict"].map(source => [`tactics_observes_move_settlement_during_${source}`, async (browser, surface) => {
    const revision = "feedback-v1";
    const practice = source.startsWith("fresh_practice_start");
    const practiceControl = source === "fresh_practice_start_without_move";
    const terminalConflict = source === "start_conflict";
    const sibling = { ...moveIntent(), play: practice ? 9 : 10 };
    const active = { ...moveIntent(), play: practice ? 10 : 11 };
    const siblingEntered = Promise.withResolvers();
    const releaseSibling = Promise.withResolvers();
    const captured = Promise.withResolvers();
    const releaseSnapshot = Promise.withResolvers();
    const retryRead = Promise.withResolvers();
    const releaseRetry = Promise.withResolvers();
    const failedRead = source === "start_refresh_retry" || practice;
    let playReads = 0;
    const mode = practice ? "practice" : "first";
    const fixture = { card: single(singleResult()), pack: puzzle(nb4, 0, null, mode),
      gets: {
        "/api/tactics/plays": route => route.fulfill({ json: [{ play: 11, puzzle: "feedback-puzzle" }] }),
        "/api/tactics/plays/11": async route => {
          const snapshot = fixture.pack;
          if (++playReads === 1) {
            if (source === "resume_read") {
              captured.resolve();
              await releaseSnapshot.promise;
            } else if (failedRead) {
              return route.fulfill({ status: 503, json: { error: "Accepted play temporarily unavailable" } });
            }
          } else if (failedRead && playReads === 2) {
            retryRead.resolve();
            await releaseRetry.promise;
          }
          return route.fulfill({ json: snapshot });
        },
        "/api/tactics/packs": route => route.fulfill({ json: { dataset, revision, themes: [{ key: "hangingPiece" }] } }),
        "/api/tactics/packs/hangingPiece": route => route.fulfill({ json: { revision,
          packs: [{ band: 1000, ceiling: 1100, done: 0 }] } }),
        "/api/tactics/packs/hangingPiece/1000": route => route.fulfill({ json: { revision, puzzles: [
          { puzzle: "feedback-puzzle", rating: 1000, done: practice, resume: !practice },
        ] } }),
      }, posts: {
        "/api/tactics/plays": async (route, intent) => {
          assert.equal(intent.practice, practice);
          const snapshot = fixture.pack;
          captured.resolve();
          await releaseSnapshot.promise;
          return route.fulfill({ json: snapshot });
        },
        "/api/tactics/plays/move": async (route, posted) => {
          if (posted.play === sibling.play) {
            assert.deepEqual(posted, sibling);
            siblingEntered.resolve();
            await releaseSibling.promise;
            return route.fulfill({ status: 409, json: { code: "stale_attempt" } });
          }
          assert.deepEqual(posted, active);
          const updated = { ...puzzle(nb4, 0, "Again", mode), play: active.play };
          if (!practice) fixture.pack = updated;
          if (terminalConflict) return route.fulfill({ status: 409, json: { code: "answer_conflict" } });
          return route.fulfill({ json: { ...updated, before_fen: nb4.fen } });
        },
      },
    };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      const database = "tempo-puzzle-command-journal";
      const key = intent => ["tactics", dataset, "move", intent.play, intent.step, "reveal"];
      const moves = practiceControl ? [sibling] : [sibling, active];
      for (const intent of moves) {
        await writeStudyJournal(page, "pending", key(intent), { kind: "move", intent }, database);
      }
      await button(page, "Tactics").click();
      try {
        await siblingEntered.promise;
        if (source === "resume_read") {
          await page.getByText("In progress", { exact: true }).click();
          await button(page, "Resume feedback-puzzle").click();
        } else {
          await page.getByRole("button", { name: /^1000–1100/ }).click();
          if (practice) await page.getByRole("button", { name: /^Puzzle 1 .*Practice$/ }).click();
          else await button(page, "Resume puzzle").click();
        }
        await captured.promise;
        assert.deepEqual(writes.filter(([endpoint]) => endpoint === "/api/tactics/plays/move"),
          [["/api/tactics/plays/move", sibling]]);
        releaseSibling.resolve();
        await waitForJournalAcknowledgement(page, "pending", key(moves.at(-1)), database);
      } finally {
        releaseSibling.resolve();
        releaseSnapshot.resolve();
      }
      if (failedRead) {
        await page.getByRole("alert").filter({ hasText: "Accepted play temporarily unavailable" }).waitFor();
        await button(page, "Reveal answer").and(page.locator(":disabled")).waitFor();
        await button(page, "Retry").click();
        try {
          await retryRead.promise;
          await button(page, "Reveal answer").and(page.locator(":disabled")).waitFor();
        } finally {
          releaseRetry.resolve();
        }
      }
      if (practice) await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      else {
        await feedback(page, nb4, 0);
        assert.equal(await button(page, "Reveal answer").count(), 0);
      }
      assert.deepEqual(writes.filter(([endpoint]) => endpoint === "/api/tactics/plays/move"),
        moves.map(intent => ["/api/tactics/plays/move", intent]));
      assert.equal(writes.filter(([endpoint]) => endpoint === "/api/tactics/plays").length, source === "resume_read" ? 0 : 1);
      assert.equal(playReads, failedRead || source === "resume_read" ? 2 : 1);
    });
  }]),
  ["tactics_detaches_receipt_observers_after_settlement", async (browser, surface) => {
    const fixture = { card: single(singleResult()), posts: {
      "/api/tactics/plays/move": route => route.fulfill({ status: 409, json: { code: "stale_attempt" } }),
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      const database = "tempo-puzzle-command-journal";
      const keys = [];
      await page.evaluate(() => {
        const originalAdd = AbortSignal.prototype.addEventListener;
        const originalRemove = AbortSignal.prototype.removeEventListener;
        const live = new Set();
        window.packObserverProbe = { live, added: 0 };
        AbortSignal.prototype.addEventListener = function(type, listener, options) {
          if (type === "abort") {
            live.add(listener);
            window.packObserverProbe.added += 1;
          }
          return originalAdd.call(this, type, listener, options);
        };
        AbortSignal.prototype.removeEventListener = function(type, listener, options) {
          if (type === "abort") live.delete(listener);
          return originalRemove.call(this, type, listener, options);
        };
      });
      for (let play = 12; play < 24; play += 1) {
        const key = ["tactics", dataset, "move", play, 0, "reveal"];
        keys.push(key);
        await writeStudyJournal(page, "pending", key, { kind: "move", intent: { ...moveIntent(), play } }, database);
      }
      await button(page, "Tactics").click();
      for (const key of keys) await waitForJournalAcknowledgement(page, "pending", key, database);
      await page.waitForTimeout(100);
      const { added, live } = await page.evaluate(() => ({
        added: window.packObserverProbe.added,
        live: window.packObserverProbe.live.size,
      }));
      assert.deepEqual(writes, keys.map(key => ["/api/tactics/plays/move", { ...moveIntent(), play: key[3] }]));
      assert.ok(added >= keys.length);
      assert.equal(live, 0, "Settled Pack replies must detach their abort observers while Pack stays mounted");
    });
  }],
  ["tactics_leaving_cancels_disposable_pack_paging", async (browser, surface) => {
    const revision = "r1";
    const entered = Promise.withResolvers();
    const release = Promise.withResolvers();
    let indexReads = 0;
    const fixture = { card: single(singleResult()), gets: {
      "/api/tactics/packs": route => {
        indexReads += 1;
        return route.fulfill({ json: { dataset, revision, themes: [{ key: "hangingPiece" }] } });
      },
      "/api/tactics/packs/hangingPiece": async route => {
        if (new URL(route.request().url()).searchParams.has("after")) {
          entered.resolve();
          await release.promise;
          return route.fulfill({ json: { revision: "r2", packs: [] } });
        }
        return route.fulfill({ json: { revision,
          packs: Array.from({ length: 50 }, (_, offset) => ({ band: 1000 + offset, ceiling: 1100 + offset, done: 0 })),
        } });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await button(page, "Tactics").click();
      await button(page, "More packs").click();
      try {
        await entered.promise;
        await button(page, "Study").click();
      } finally {
        release.resolve();
      }
      await page.waitForTimeout(180);
      assert.equal(indexReads, 1);
      assert.deepEqual(writes, []);
    });
  }],
  ...["resume", "refresh"].map(action => [`tactics_cancels_manual_${action}_on_visibility_loss`, async (browser, surface) => {
    const refresh = action === "refresh";
    const entered = Promise.withResolvers();
    const release = Promise.withResolvers();
    const revision = "feedback-v1";
    const initial = puzzle(longer, 0, null, "first");
    const advanced = puzzle(longer, 2, null, "first");
    const session = refresh ? { dataset, revision, play: 11, theme: "hangingPiece", band: null } : null;
    const held = refresh ? 2 : 1;
    let playReads = 0;
    const fixture = { card: single(), session, gets: {
      "/api/tactics/packs": route => route.fulfill({ json: { dataset, revision, themes: [{ key: "hangingPiece" }] } }),
      "/api/tactics/packs/hangingPiece": route => route.fulfill({ json: { revision, packs: [] } }),
      "/api/tactics/plays": route => route.fulfill({ json: [{ play: 11, puzzle: initial.puzzle }] }),
      "/api/tactics/plays/11": async route => {
        const sequence = ++playReads;
        if (sequence === held) {
          entered.resolve();
          await release.promise;
        }
        await route.fulfill({ json: sequence > held ? advanced : initial }).catch(error => {
          if (sequence !== held) throw error;
        });
      },
    }, posts: { "/api/tactics/plays/move": route => route.fulfill({ status: 409, json: { code: "stale_attempt" } }) } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await page.evaluate(() => {
        const fetchPage = window.fetch;
        const signals = [];
        window.packPlaySignals = signals;
        window.fetch = function(path, options) {
          if (path === "/api/tactics/plays/11") signals.push(options.signal);
          return fetchPage.call(this, path, options);
        };
      });
      const hidden = value => page.evaluate(value => {
        Object.defineProperty(document, "hidden", { configurable: true, value });
        document.dispatchEvent(new Event("visibilitychange"));
      }, value);
      await button(page, "Tactics").click();
      if (refresh) await button(page, "Reveal answer").click();
      else {
        await page.getByText("In progress", { exact: true }).click();
        await button(page, "Resume feedback-puzzle").click();
      }
      try {
        await entered.promise;
        if (refresh) {
          await page.getByRole("banner").getByRole("button", { name: "Capture", exact: true }).click();
          await page.getByRole("dialog").waitFor();
        } else await hidden(true);
        assert.equal(await page.evaluate(() => window.packPlaySignals.at(-1).aborted), true,
          "Suspending Pack must immediately cancel its manual addressed read");
        if (!refresh) {
          const saved = await page.evaluate(() => sessionStorage.getItem("tempo.tactic-pack-session"));
          assert.equal(saved, null, "An interrupted Resume must not write an unverified play");
        }
      } finally {
        release.resolve();
      }
      if (refresh) await button(page, "Close").click();
      else await hidden(false);
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await boardMatches(page, position(longer, 2));
      assert.equal(playReads, held + 1);
      assert.deepEqual(writes, refresh ? [["/api/tactics/plays/move", moveIntent()]] : []);
    });
  }]),
  ...["hide", "remount"].map(suspension => [`tactics_preserves_start_during_journal_admission_${suspension}`, async (browser, surface) => {
    const revision = "feedback-v1";
    const playView = puzzle(nb4, 0, null, "first");
    const database = "tempo-puzzle-command-journal";
    const fixture = { card: single(), gets: {
      "/api/tactics/packs": route => route.fulfill({ json: { dataset, revision, themes: [{ key: "hangingPiece" }] } }),
      "/api/tactics/packs/hangingPiece": route => route.fulfill({ json: { revision, packs: [{ band: 1000, ceiling: 1100, done: 0 }] } }),
      "/api/tactics/packs/hangingPiece/1000": route => route.fulfill({ json: { revision,
        puzzles: [{ puzzle: playView.puzzle, rating: 1000, done: false, resume: false }] } }),
      "/api/tactics/plays/11": route => route.fulfill({ json: playView }),
    }, posts: { "/api/tactics/plays": route => route.fulfill({ json: playView }) } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await page.evaluate(dataset => {
        const getAll = IDBObjectStore.prototype.getAll;
        IDBObjectStore.prototype.getAll = function(range, limit) {
          const request = getAll.call(this, range, limit);
          if (range?.lower?.[0] === "tactics" && range.lower[1] === dataset) {
            request.addEventListener("success", () => {
              if (request.result.length === 0) window.packSweepReady = true;
            });
          }
          return request;
        };
      }, dataset);
      await button(page, "Tactics").click();
      await page.getByRole("button", { name: /^1000–1100/ }).click();
      const start = button(page, "Play next puzzle");
      await start.waitFor();
      await page.waitForFunction(() => window.packSweepReady);
      await holdNextPackJournalOpen(page, database);
      const snapshot = () => page.evaluate(() => JSON.parse(sessionStorage.getItem("tempo.tactic-pack-session")));
      const hidden = value => page.evaluate(value => {
        Object.defineProperty(document, "hidden", { configurable: true, value });
        document.dispatchEvent(new Event("visibilitychange"));
      }, value);
      await start.click();
      await page.waitForFunction(() => typeof window.releasePackJournalOpen === "function");
      const { request } = await snapshot();
      assert.ok(request);
      if (suspension === "hide") {
        await hidden(true);
        await page.evaluate(() => window.releasePackJournalOpen());
        const key = ["tactics", dataset, "start", request];
        for (let i = 0; i < 100 && !(await readStudyJournal(page, "pending", key, database)); i++) {
          await page.waitForTimeout(10);
        }
        assert.ok(await readStudyJournal(page, "pending", key, database));
        assert.equal((await snapshot()).request, request);
        assert.deepEqual(writes, []);
        await hidden(false);
      } else {
        await button(page, "Study").click();
        await button(page, "Tactics").click();
        await start.and(page.locator(":disabled")).waitFor();
        await page.waitForTimeout(75);
        assert.equal((await snapshot()).request, request);
        assert.deepEqual(writes, []);
        await page.evaluate(() => window.releasePackJournalOpen());
      }
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      assert.deepEqual(writes, [["/api/tactics/plays", { puzzle: playView.puzzle, practice: false, request, dataset, revision }]]);
    });
  }]),
  ...[true, false].map(catalog => [`tactics_deselected_play_recovers_without_reopening_${catalog ? "with" : "without"}_catalog`, async (browser, surface) => {
    const revision = "feedback-v1";
    const database = "tempo-puzzle-command-journal";
    const key = ["tactics", dataset, "move", 11, 0, "reveal"];
    const fixture = { card: single(), pack: puzzle(nb4, 0, null, "first"),
      session: { dataset, play: 11, revision, theme: "hangingPiece" },
      gets: catalog ? undefined : { "/api/tactics/packs": route => route.fulfill({
        status: 503, json: { error: "Catalog unavailable" },
      }) }, posts: {
        "/api/tactics/plays/move": route => route.fulfill({
          json: { ...puzzle(nb4, 0, "Again", "first"), before_fen: nb4.fen },
        }),
      } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      const hidden = value => page.evaluate(value => {
        Object.defineProperty(document, "hidden", { configurable: true, value });
        document.dispatchEvent(new Event("visibilitychange"));
      }, value);
      await button(page, "Tactics").click();
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await writeStudyJournal(page, "pending", key, { kind: "move", intent: moveIntent() }, database);
      await button(page, "Back to packs").click();
      await hidden(true);
      await hidden(false);
      await waitForJournalAcknowledgement(page, "pending", key, database);
      // Let any presentation triggered by the receipt finish its addressed fetch.
      await page.waitForTimeout(100);
      assert.equal(await page.getByRole("heading", { name: "Lichess puzzle" }).count(), 0);
      assert.deepEqual(writes, [["/api/tactics/plays/move", moveIntent()]]);
    });
  }]),
  ["tactics_preserves_move_during_journal_admission_remount", async (browser, surface) => {
    const revision = "feedback-v1";
    const database = "tempo-puzzle-command-journal";
    const key = ["tactics", dataset, "move", 11, 0, "reveal"];
    const fixture = { card: single(), pack: puzzle(nb4, 0, null, "first"),
      session: { dataset, play: 11, revision, theme: "hangingPiece" }, posts: {
        "/api/tactics/plays/move": route => {
          fixture.pack = puzzle(nb4, 0, "Again", "first");
          return route.fulfill({ json: { ...fixture.pack, before_fen: nb4.fen } });
        },
      } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await page.evaluate(dataset => {
        const getAll = IDBObjectStore.prototype.getAll;
        IDBObjectStore.prototype.getAll = function(range, limit) {
          const request = getAll.call(this, range, limit);
          if (range?.lower?.[0] === "tactics" && range.lower[1] === dataset && range.lower.length === 2) {
            request.addEventListener("success", () => {
              if (request.result.length === 0) window.packSweepReady = true;
            });
          }
          return request;
        };
      }, dataset);
      await button(page, "Tactics").click();
      const reveal = button(page, "Reveal answer");
      await reveal.and(page.locator(":enabled")).waitFor();
      await page.waitForFunction(() => window.packSweepReady);
      await holdNextPackJournalOpen(page, database);
      await reveal.click();
      await page.waitForFunction(() => typeof window.releasePackJournalOpen === "function");
      await button(page, "Study").click();
      await button(page, "Tactics").click();
      await reveal.waitFor();
      await page.waitForTimeout(75);
      assert.equal(await reveal.isDisabled(), true, "A returning board must hold the exact still-admitting Move");
      assert.deepEqual(writes, []);
      await page.evaluate(() => window.releasePackJournalOpen());
      await feedback(page, nb4, 0);
      await waitForJournalAcknowledgement(page, "pending", key, database);
      assert.deepEqual(writes, [["/api/tactics/plays/move", moveIntent()]]);
    });
  }],
  ...["hidden", "capture"].map(reason => [`tactics_pauses_saved_moves_for_${reason}`, async (browser, surface) => {
    const first = Promise.withResolvers();
    const release = Promise.withResolvers();
    const db = "tempo-puzzle-command-journal";
    const intents = Array.from({ length: 12 }, (_, i) => ({ ...moveIntent(), play: 100 + i }));
    const key = intent => ["tactics", dataset, "move", intent.play, 0, "reveal"];
    const fixture = { card: single(), posts: {
      "/api/tactics/plays/move": async (route, intent) => {
        if (intent.play === intents[0].play) {
          first.resolve();
          await release.promise;
        }
        return route.fulfill({ status: 409, json: { code: "stale_attempt" } });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      for (const intent of intents) {
        await writeStudyJournal(page, "pending", key(intent), { kind: "move", intent }, db);
      }
      const visibility = hidden => page.evaluate(hidden => {
        Object.defineProperty(document, "hidden", { configurable: true, value: hidden });
        document.dispatchEvent(new Event("visibilitychange"));
      }, hidden);
      await button(page, "Tactics").click();
      await first.promise;
      if (reason === "hidden") await visibility(true);
      else {
        await page.getByRole("banner").getByRole("button", { name: "Capture", exact: true }).click();
        await page.getByRole("dialog").waitFor();
      }
      release.resolve();
      await page.waitForTimeout(250);
      assert.deepEqual(writes.map(([, intent]) => intent), [intents[0]],
        "A suspended Pack must finish only its already sent command");
      assert.equal(await readStudyJournal(page, "pending", key(intents[0]), db), undefined);
      assert.ok(await readStudyJournal(page, "pending", key(intents[1]), db));
      if (reason === "hidden") await visibility(false);
      else await button(page, "Close").click();
      for (let i = 0; writes.length < intents.length && i < 100; i++) await page.waitForTimeout(25);
      assert.deepEqual(writes.map(([, intent]) => intent), intents);
    });
  }]),
  ...["hide", "remount"].map(suspension => [`tactics_parks_failed_delivery_across_${suspension}`, async (browser, surface) => {
    const first = Promise.withResolvers();
    const release = Promise.withResolvers();
    const failed = { ...moveIntent(), play: 100 };
    const later = { ...failed, play: 101 };
    const db = "tempo-puzzle-command-journal";
    const key = intent => ["tactics", dataset, "move", intent.play, 0, "reveal"];
    let retry = false;
    const fixture = { card: single(), posts: {
      "/api/tactics/plays/move": async (route, intent) => {
        if (intent.play === failed.play && !retry) {
          first.resolve();
          await release.promise;
          return route.fulfill({ status: 503, json: { error: "Saved command failed" } });
        }
        return route.fulfill({ status: 409, json: { code: "stale_attempt" } });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      for (const intent of [failed, later]) {
        await writeStudyJournal(page, "pending", key(intent), { kind: "move", intent }, db);
      }
      const visibility = hidden => page.evaluate(hidden => {
        Object.defineProperty(document, "hidden", { configurable: true, value: hidden });
        document.dispatchEvent(new Event("visibilitychange"));
      }, hidden);
      await button(page, "Tactics").click();
      await first.promise;
      if (suspension === "hide") await visibility(true);
      else await button(page, "Study").click();
      release.resolve();
      if (suspension === "hide") await visibility(false);
      else await button(page, "Tactics").click();
      await page.getByText("Saved command failed").waitFor();
      for (let i = 0; writes.length < 2 && i < 100; i++) await page.waitForTimeout(25);
      assert.deepEqual(writes.map(([, intent]) => intent), [failed, later]);
      assert.ok(await readStudyJournal(page, "pending", key(failed), db));
      retry = true;
      await button(page, "Retry").click();
      for (let i = 0; writes.length < 3 && i < 100; i++) await page.waitForTimeout(25);
      assert.deepEqual(writes.map(([, intent]) => intent), [failed, later, failed]);
    });
  }]),
  ["tactics_resumes_deferred_receipts_after_selected_read_retry", async (browser, surface) => {
    const release = Promise.withResolvers();
    const earlier = moveIntent();
    const unrelated = { ...earlier, play: 12 };
    const db = "tempo-puzzle-command-journal";
    const key = intent => ["tactics", dataset, "move", intent.play, intent.step, "reveal"];
    let reads = 0;
    const fixture = { card: single(), session: { dataset, play: earlier.play, revision: "feedback-v1", theme: "mix" },
      gets: { "/api/tactics/plays/11": async route => {
        if (++reads === 1) {
          await release.promise;
          return route.fulfill({ status: 503, json: { error: "Selected play unavailable" } });
        }
        return route.fulfill({ json: puzzle(longer, 2, null, "first") });
      } },
      posts: { "/api/tactics/plays/move": route => route.fulfill({ status: 409, json: { code: "stale_attempt" } }) },
    };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      for (const intent of [earlier, unrelated]) {
        await writeStudyJournal(page, "pending", key(intent), { kind: "move", intent }, db);
      }
      await button(page, "Tactics").click();
      await waitForJournalAcknowledgement(page, "pending", key(unrelated), db);
      release.resolve();
      await page.getByText("Selected play unavailable").waitFor();
      assert.deepEqual(writes.map(([, intent]) => intent), [unrelated]);
      await button(page, "Retry").click();
      await waitForJournalAcknowledgement(page, "pending", key(earlier), db);
      assert.deepEqual(writes.map(([, intent]) => intent), [unrelated, earlier]);
    });
  }],
  ["tactics_restarts_a_completed_scan_to_discover_earlier_keys", async (browser, surface) => {
    const first = { ...moveIntent(), play: 200 };
    const laterSaved = { ...moveIntent(), play: 100 };
    const db = "tempo-puzzle-command-journal";
    const key = intent => ["tactics", dataset, "move", intent.play, 0, "reveal"];
    const fixture = { card: single(), posts: {
      "/api/tactics/plays/move": route => route.fulfill({ status: 409, json: { code: "stale_attempt" } }),
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      const save = intent => writeStudyJournal(page, "pending", key(intent), { kind: "move", intent }, db);
      await save(first);
      await page.evaluate(dataset => {
        const getAll = IDBObjectStore.prototype.getAll;
        IDBObjectStore.prototype.getAll = function(range, limit) {
          const request = getAll.call(this, range, limit);
          if (range?.lower?.[0] === "tactics" && range.lower[1] === dataset) {
            request.addEventListener("success", () => {
              if (request.result.length === 0) window.packAuditExhausted = true;
            });
          }
          return request;
        };
      }, dataset);
      await button(page, "Tactics").click();
      await page.waitForFunction(() => window.packAuditExhausted);
      const visibility = hidden => page.evaluate(hidden => {
        Object.defineProperty(document, "hidden", { configurable: true, value: hidden });
        document.dispatchEvent(new Event("visibilitychange"));
      }, hidden);
      await visibility(true);
      await save(laterSaved);
      await visibility(false);
      await waitForJournalAcknowledgement(page, "pending", key(laterSaved), db);
      assert.deepEqual(writes.map(([, intent]) => intent), [first, laterSaved]);
    });
  }],
  ["tactics_refreshes_dataset_before_recovery_after_hide", async (browser, surface) => {
    const first = Promise.withResolvers();
    const release = Promise.withResolvers();
    const replacement = "replacement-pack-dataset";
    const firstIntent = { ...moveIntent(), play: 100 };
    const old = { ...firstIntent, play: 101 };
    const current = { ...firstIntent, play: 200, dataset: replacement };
    const db = "tempo-puzzle-command-journal";
    const key = intent => ["tactics", intent.dataset, "move", intent.play, 0, "reveal"];
    const fixture = { card: single(), posts: {
      "/api/tactics/plays/move": async (route, intent) => {
        if (intent.play === firstIntent.play) {
          first.resolve();
          await release.promise;
        }
        return route.fulfill({ status: 409, json: { code: "stale_attempt" } });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      for (const intent of [firstIntent, old, current]) {
        await writeStudyJournal(page, "pending", key(intent), { kind: "move", intent }, db);
      }
      const visibility = hidden => page.evaluate(hidden => {
        Object.defineProperty(document, "hidden", { configurable: true, value: hidden });
        document.dispatchEvent(new Event("visibilitychange"));
      }, hidden);
      await button(page, "Tactics").click();
      await first.promise;
      await visibility(true);
      fixture.contextDataset = replacement;
      release.resolve();
      await visibility(false);
      for (let i = 0; writes.length < 2 && i < 100; i++) await page.waitForTimeout(25);
      assert.deepEqual(writes.map(([, intent]) => intent), [firstIntent, current]);
      assert.ok(await readStudyJournal(page, "pending", key(old), db));
    });
  }],
  ...[false, true].map(predecessor => [`tactics_recovery_yields_after_eight_${predecessor ? "with_predecessor" : "indexed"}_entries`, async (browser, surface) => {
    const db = "tempo-puzzle-command-journal";
    const first = { ...moveIntent(), play: 100 };
    let retry = false;
    const fixture = { card: single(), posts: {
      "/api/tactics/plays/move": (route, intent) => intent.play === first.play && !retry
        ? route.fulfill({ status: 503, json: { error: "Saved move failed" } })
        : route.fulfill({ status: 409, json: { code: "stale_attempt" } }),
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      for (let play = 100; play < 112; play++) {
        const intent = { ...first, play };
        await writeStudyJournal(page, "pending", ["tactics", dataset, "move", play, 0, "reveal"],
          { kind: "move", intent }, db);
      }
      if (predecessor) await page.evaluate(command => {
        sessionStorage.setItem("tempo.lichess.v1.tactics", JSON.stringify(command));
      }, { kind: "move", intent: { ...first, play: 200 } });
      await page.evaluate(dataset => {
        const getAll = IDBObjectStore.prototype.getAll;
        const setTimeout = window.setTimeout;
        const getItem = Storage.prototype.getItem;
        let countedPredecessor = false;
        const counts = { turns: [], reads: 0 };
        window.packRecoveryProbe = counts;
        IDBObjectStore.prototype.getAll = function(range, limit) {
          if (range?.lower?.[0] === "tactics" && range.lower[1] === dataset) counts.reads++;
          return getAll.call(this, range, limit);
        };
        Storage.prototype.getItem = function(key) {
          const value = getItem.call(this, key);
          if (!countedPredecessor && this === sessionStorage && key === "tempo.lichess.v1.tactics" && value) {
            counts.reads++;
            countedPredecessor = true;
          }
          return value;
        };
        window.setTimeout = function(callback, delay, ...args) {
          if (delay === 0 && counts.reads) {
            counts.turns.push(counts.reads);
            counts.reads = 0;
            countedPredecessor = false;
          }
          return setTimeout.call(this, callback, delay, ...args);
        };
      }, dataset);
      await button(page, "Tactics").click();
      const count = predecessor ? 13 : 12;
      for (let i = 0; writes.length < count && i < 100; i++) await page.waitForTimeout(25);
      assert.equal(writes.length, count);
      const { turns, reads } = await page.evaluate(() => window.packRecoveryProbe);
      assert.ok(turns.includes(8), JSON.stringify({ turns, reads }));
      assert.ok(Math.max(...turns, reads) <= 8, JSON.stringify({ turns, reads }));
      await page.getByText("Saved move failed").waitFor();
      retry = true;
      await button(page, "Retry").click();
      for (let i = 0; writes.length < count + 1 && i < 100; i++) await page.waitForTimeout(25);
      assert.equal(writes.length, count + 1);
      assert.deepEqual(writes[count][1], first);
    });
  }]),
  ["tactics_bounds_matching_and_unrelated_receipts_independently", async (browser, surface) => {
    const active = moveIntent();
    const sibling = { ...active, play: 12 };
    const waiting = { ...active, play: 13 };
    const activeEntered = Promise.withResolvers();
    const siblingEntered = Promise.withResolvers();
    const releaseActive = Promise.withResolvers();
    const releaseSibling = Promise.withResolvers();
    const fixture = { card: single(singleResult()), pack: puzzle(nb4, 0, null, "first"),
      session: { dataset, play: 11, revision: "feedback-v1", theme: "mix", band: null },
      posts: { "/api/tactics/plays/move": async (route, intent) => {
        if (intent.play === active.play) {
          activeEntered.resolve();
          await releaseActive.promise;
          fixture.pack = puzzle(nb4, 0, "Again", "first");
          return route.fulfill({ json: { ...fixture.pack, before_fen: nb4.fen } });
        }
        if (intent.play === sibling.play) {
          siblingEntered.resolve();
          await releaseSibling.promise;
        }
        return route.fulfill({ status: 409, json: { code: "stale_attempt" } });
      } } };
    await mounted(browser, surface, fixture, async ({ page, reads, writes }) => {
      const db = "tempo-puzzle-command-journal";
      const key = intent => ["tactics", dataset, "move", intent.play, 0, "reveal"];
      for (const intent of [active, sibling, waiting]) {
        await writeStudyJournal(page, "pending", key(intent), { kind: "move", intent }, db);
      }
      await button(page, "Tactics").click();
      try {
        await Promise.race([Promise.all([activeEntered.promise, siblingEntered.promise]),
          page.waitForTimeout(850).then(() => assert.fail("Matching recovery and sibling recovery did not overlap"))]);
        await button(page, "Reveal answer").and(page.locator(":disabled")).waitFor();
        assert.ok(reads.includes("/api/tactics/packs"));
        assert.deepEqual(writes.map(([, intent]) => intent).sort((a, b) => a.play - b.play), [active, sibling]);
        releaseSibling.resolve();
        await waitForJournalAcknowledgement(page, "pending", key(waiting), db);
        assert.deepEqual(await readStudyJournal(page, "pending", key(active), db), { kind: "move", intent: active });
      } finally {
        releaseActive.resolve();
        releaseSibling.resolve();
      }
      await feedback(page, nb4, 0);
      assert.equal(writes.length, 3);
    });
  }],
  ["tactics_continues_after_solving_with_unrelated_move_held", async (browser, surface) => {
    const revision = "feedback-v1";
    const sibling = { ...moveIntent(), play: 12 };
    const active = moveIntent(0, nb4.moves[0]);
    const entered = Promise.withResolvers();
    const release = Promise.withResolvers();
    const fixture = { card: single(singleResult()), pack: puzzle(nb4, 0, null, "first"),
      session: { dataset, play: 11, revision, theme: "hangingPiece", band: null },
      gets: {
        "/api/tactics/packs": route => route.fulfill({ json: { dataset, revision, themes: [{ key: "hangingPiece" }] } }),
        "/api/tactics/packs/hangingPiece": route => route.fulfill({ json: { revision, packs: [{ band: 1000, ceiling: 1100, done: 0 }] } }),
      }, posts: { "/api/tactics/plays/move": async (route, intent) => {
        if (intent.play === sibling.play) {
          assert.deepEqual(intent, sibling);
          entered.resolve();
          await release.promise;
          return route.fulfill({ status: 409, json: { code: "stale_attempt" } });
        }
        assert.deepEqual(intent, active);
        return route.fulfill({ json: { ...puzzle(nb4, 1, "Good", "first"), before_fen: nb4.fen } });
      } } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      const key = ["tactics", dataset, "move", sibling.play, 0, "reveal"];
      const database = "tempo-puzzle-command-journal";
      const command = { kind: "move", intent: sibling };
      await writeStudyJournal(page, "pending", key, command, database);
      await button(page, "Tactics").click();
      try {
        await entered.promise;
        await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
        await move(page, nb4.moves[0]);
        await status(page, "Good").waitFor();
        await page.getByRole("button", { name: /^1000–1100/ }).waitFor();
        assert.deepEqual(await readStudyJournal(page, "pending", key, database), command);
        assert.deepEqual(writes, [sibling, active].map(intent => ["/api/tactics/plays/move", intent]));
      } finally {
        release.resolve();
      }
      await waitForJournalAcknowledgement(page, "pending", key, database);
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
  ...["deliver_saved_move", "restore_saved_play"].map(operation => [`tactics_${operation}_with_bad_predecessor`, async (browser, surface) => {
    const fixture = { card: single(singleResult()), pack: puzzle(nb4, 0, null, "first"),
      session: { dataset, play: 11, revision: "feedback-v1", theme: "mix", band: null }, posts: {
        "/api/tactics/plays/move": (route, intent) => {
          assert.deepEqual(intent, moveIntent());
          fixture.pack = puzzle(nb4, 0, "Again", "first");
          return route.fulfill({ json: { ...fixture.pack, before_fen: nb4.fen } });
        },
      } };
    await mounted(browser, surface, fixture, async ({ page, writes, reads }) => {
      await page.evaluate(intent => sessionStorage.setItem("tempo.lichess.v1.tactics", JSON.stringify({ kind: "move", intent })),
        { ...moveIntent(0, "invalid"), play: 12 });
      if (operation === "deliver_saved_move") {
        await writeStudyJournal(page, "pending", ["tactics", dataset, "move", 11, 0, "reveal"],
          { kind: "move", intent: moveIntent() }, "tempo-puzzle-command-journal");
      }
      await button(page, "Tactics").click();
      if (operation === "restore_saved_play") {
        await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
        assert.deepEqual(writes, []);
        await button(page, "Reveal answer").click();
      }
      await feedback(page, nb4, 0);
      assert.equal(reads.filter(read => read === "/api/tactics/plays/11").length,
        operation === "deliver_saved_move" ? 2 : 1);
      assert.deepEqual(writes, [["/api/tactics/plays/move", moveIntent()]]);
    });
  }]),
  ...[11, 12].map(play => [`tactics_retry_${play === 11 ? "displayed" : "unrelated"}_saved_move`, async (browser, surface) => {
    const intent = { ...moveIntent(), play };
    const deliveryStarted = Promise.withResolvers();
    const allowFailure = Promise.withResolvers();
    let deliveries = 0;
    const fixture = { card: single(singleResult()), pack: puzzle(nb4, 0, null, "first"),
      session: { dataset, play: 11, revision: "feedback-v1", theme: "mix", band: null }, posts: {
        "/api/tactics/plays/move": async (route, posted) => {
          assert.deepEqual(posted, intent);
          if (++deliveries === 1) {
            deliveryStarted.resolve();
            if (play !== 11) await allowFailure.promise;
            return route.fulfill({ status: 503, json: { error: "Puzzle move delivery failed" } });
          }
          if (play !== 11) return route.fulfill({ status: 409, json: { code: "stale_attempt" } });
          fixture.pack = puzzle(nb4, 0, "Again", "first");
          return route.fulfill({ json: { ...fixture.pack, before_fen: nb4.fen } });
        },
      } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      const key = ["tactics", dataset, "move", play, 0, "reveal"];
      const command = { kind: "move", intent };
      const database = "tempo-puzzle-command-journal";
      await writeStudyJournal(page, "pending", key, command, database);
      await button(page, "Tactics").click();
      try {
        await deliveryStarted.promise;
        await page.getByRole("heading", { name: "Lichess puzzle" }).waitFor();
        await boardMatches(page, new Chess(nb4.fen));
        const reveal = button(page, "Reveal answer");
        await reveal.and(page.locator(play === 11 ? ":disabled" : ":enabled")).waitFor();
      } finally {
        allowFailure.resolve();
      }
      assert.deepEqual(await readStudyJournal(page, "pending", key, database), command);
      await button(page, "Retry").click();
      if (play === 11) await feedback(page, nb4, 0);
      else await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await button(page, "Retry").waitFor({ state: "hidden" });
      assert.equal(await readStudyJournal(page, "pending", key, database), undefined);
      assert.deepEqual(writes, [["/api/tactics/plays/move", intent], ["/api/tactics/plays/move", intent]]);
    });
  }]),
  ...[false, true].map(hasPlay => [`tactics_browse_while_saved_start_is_held_${hasPlay ? "with_play" : "without_play"}`, async (browser, surface) => {
    const revision = "feedback-v1";
    const started = Promise.withResolvers();
    const finish = Promise.withResolvers();
    const first = { dataset, revision, puzzle: "feedback-puzzle", practice: false,
      request: "12345678-1234-1234-1234-123456789010" };
    const second = { ...first, request: "12345678-1234-1234-1234-123456789011" };
    const fixture = { card: single(singleResult()), pack: puzzle(nb4, 0, null, "first"),
      session: { dataset, revision, play: hasPlay ? 11 : null, theme: "hangingPiece", band: null, request: first.request },
      gets: {
        "/api/tactics/packs": route => route.fulfill({ json: { dataset, revision, themes: [{ key: "hangingPiece" }] } }),
        "/api/tactics/packs/hangingPiece": route => route.fulfill({ json: { revision, packs: [{ band: 1000, ceiling: 1100, done: 0 }] } }),
        "/api/tactics/packs/hangingPiece/1000": route => route.fulfill({ json: { revision,
          puzzles: [{ puzzle: "feedback-puzzle", rating: 1000, done: false, resume: false }] } }),
      }, posts: { "/api/tactics/plays": async (route, intent) => {
        if (intent.request === second.request) {
          assert.deepEqual(intent, second);
          return route.fulfill({ status: 409, json: { code: "stale_attempt" } });
        }
        assert.deepEqual(intent, first);
        started.resolve();
        await finish.promise;
        return route.fulfill({ json: fixture.pack });
      } } };
    await mounted(browser, surface, fixture, async ({ page, writes, reads }) => {
      const database = "tempo-puzzle-command-journal";
      const key = intent => ["tactics", dataset, "start", intent.request];
      for (const intent of [first, second]) await writeStudyJournal(page, "pending", key(intent), { kind: "start", intent }, database);
      await button(page, "Tactics").click();
      try {
        await started.promise;
        if (hasPlay) await button(page, "Back to packs").click();
        await page.getByLabel("Theme").waitFor();
        await page.getByRole("button", { name: /^1000–1100/ }).click();
        await button(page, "Play next puzzle").and(page.locator(":enabled")).waitFor();
        await waitForJournalAcknowledgement(page, "pending", key(second), database);
        assert.deepEqual(await readStudyJournal(page, "pending", key(first), database), { kind: "start", intent: first });
        assert.deepEqual(writes.map(([, intent]) => intent.request).sort(), [first.request, second.request]);
      } finally {
        finish.resolve();
      }
      await waitForJournalAcknowledgement(page, "pending", key(first), database);
      await waitForJournalAcknowledgement(page, "pending", key(second), database);
      assert.equal(await page.getByRole("heading", { name: "Lichess puzzle" }).count(), 0);
      const session = await page.evaluate(() => JSON.parse(sessionStorage.getItem("tempo.tactic-pack-session")));
      assert.deepEqual(session, { dataset, revision, play: null, theme: "hangingPiece", band: 1000, request: null });
      assert.equal(reads.filter(read => read === "/api/tactics/plays/11").length, hasPlay ? 1 : 0);
      assert.deepEqual(writes.map(([, intent]) => intent.request).sort(), [first.request, second.request]);
    });
  }]),
  ["tactics_recovers_deselected_start_after_a_band_change", async (browser, surface) => {
    const revision = "feedback-v1";
    const database = "tempo-puzzle-command-journal";
    const intent = { dataset, revision, puzzle: "feedback-puzzle", practice: false,
      request: "12345678-1234-1234-1234-123456789016" };
    const key = ["tactics", dataset, "start", intent.request];
    const fixture = { card: single(), pack: puzzle(nb4, 0, null, "first"),
      session: { dataset, revision, theme: "hangingPiece", band: 900, request: intent.request },
      gets: {
        "/api/tactics/packs": route => route.fulfill({ json: { dataset, revision, themes: [{ key: "hangingPiece" }] } }),
        "/api/tactics/packs/hangingPiece": route => route.fulfill({ json: { revision,
          packs: [{ band: 900, ceiling: 1000, done: 0 }, { band: 1000, ceiling: 1100, done: 0 }] } }),
        "/api/tactics/packs/hangingPiece/900": route => route.fulfill({ json: { revision,
          puzzles: [{ puzzle: intent.puzzle, rating: 900, done: false, resume: false }] } }),
        "/api/tactics/packs/hangingPiece/1000": route => route.fulfill({ json: { revision,
          puzzles: [{ puzzle: "other-puzzle", rating: 1000, done: false, resume: false }] } }),
      }, posts: { "/api/tactics/plays": route => route.fulfill({ json: fixture.pack }) } };
    await mounted(browser, surface, fixture, async ({ page, reads, writes }) => {
      await writeStudyJournal(page, "pending", key, { kind: "start", intent }, database);
      await page.evaluate(key => {
        const get = IDBObjectStore.prototype.get;
        const held = Promise.withResolvers();
        window.finishStartRead = held.resolve;
        IDBObjectStore.prototype.get = function(address) {
          const request = get.call(this, address);
          if (!window.startReadHeld && this.transaction.mode === "readonly" && indexedDB.cmp(address, key) === 0) {
            window.startReadHeld = true;
            return { get result() { return held.promise.then(() => request.result); } };
          }
          return request;
        };
        const getAll = IDBObjectStore.prototype.getAll;
        IDBObjectStore.prototype.getAll = function(range, limit) {
          const request = getAll.call(this, range, limit);
          if (range?.lower?.length === key.length && indexedDB.cmp(range.lower, key) === 0) {
            request.addEventListener("success", () => {
              if (request.result.length === 0) window.startSweepFinished = true;
            });
          }
          return request;
        };
      }, key);
      await button(page, "Tactics").click();
      await page.waitForFunction(() => window.startReadHeld && window.startSweepFinished);
      assert.deepEqual(writes, []);
      const newBand = page.getByRole("button", { name: /^1000–1100/ });
      await newBand.click();
      await button(page, "Play next puzzle").and(page.locator(":enabled")).waitFor();
      try {
        // The abandoned addressed read remains held while unrelated replay takes ownership.
        await waitForJournalAcknowledgement(page, "pending", key, database);
      } finally {
        await page.evaluate(() => window.finishStartRead());
      }
      assert.equal(await newBand.getAttribute("aria-expanded"), "true");
      assert.equal(await page.getByRole("heading", { name: "Lichess puzzle" }).count(), 0);
      assert.equal(reads.filter(read => read === "/api/tactics/plays/11").length, 0);
      assert.deepEqual(writes, [["/api/tactics/plays", intent]]);
    });
  }],
  ["tactics_recovers_old_play_receipt_after_a_retained_successor", async (browser, surface) => {
    const revision = "feedback-v1";
    const database = "tempo-puzzle-command-journal";
    const intent = { dataset, revision, puzzle: "successor-puzzle", practice: false,
      request: "12345678-1234-1234-1234-123456789017" };
    const start = ["tactics", dataset, "start", intent.request];
    const move = ["tactics", dataset, "move", 11, 0, "reveal"];
    const successor = { ...puzzle(longer, 0, null, "first"), play: 12, puzzle: intent.puzzle };
    const finishStart = Promise.withResolvers();
    const fixture = { card: single(), session: { dataset, revision, theme: "hangingPiece", band: null,
      play: 11, request: intent.request }, gets: {
      "/api/tactics/plays/11": route => route.fulfill({ status: 503, json: { error: "Previous puzzle unavailable" } }),
      "/api/tactics/plays/12": route => route.fulfill({ json: successor }),
    }, posts: {
      "/api/tactics/plays": async route => {
        await finishStart.promise;
        return route.fulfill({ json: successor });
      },
      "/api/tactics/plays/move": route => route.fulfill({
        json: { ...puzzle(nb4, 0, "Again", "first"), before_fen: nb4.fen },
      }),
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      // A peer tab can retain an exact earlier Move while this tab remembers a successor.
      await writeStudyJournal(page, "pending", move, { kind: "move", intent: moveIntent() }, database);
      await writeStudyJournal(page, "pending", start, { kind: "start", intent }, database);
      await page.evaluate(start => {
        const getAll = IDBObjectStore.prototype.getAll;
        IDBObjectStore.prototype.getAll = function(range, limit) {
          const request = getAll.call(this, range, limit);
          if (range?.lower?.length === start.length && indexedDB.cmp(range.lower, start) === 0) {
            request.addEventListener("success", () => {
              if (request.result.length === 0) window.successorSweepFinished = true;
            });
          }
          return request;
        };
      }, start);
      await button(page, "Tactics").click();
      try {
        await page.getByRole("alert").filter({ hasText: "Previous puzzle unavailable" }).waitFor();
        await page.waitForFunction(() => window.successorSweepFinished);
      } finally {
        finishStart.resolve();
      }
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await waitForJournalAcknowledgement(page, "pending", move, database);
      await boardMatches(page, new Chess(successor.fen));
      assert.deepEqual(writes, [["/api/tactics/plays", intent], ["/api/tactics/plays/move", moveIntent()]]);
    });
  }],
  ["tactics_keeps_conflicting_predecessor_start", async (browser, surface) => {
    const intent = { dataset, revision: "feedback-v1", puzzle: "feedback-puzzle", practice: false,
      request: "12345678-1234-1234-1234-123456789012" };
    const retained = { kind: "start", intent };
    const predecessor = { kind: "start", intent: { ...intent, puzzle: "other-puzzle", practice: true } };
    const fixture = { card: single(singleResult()), pack: puzzle(nb4, 0, null, "first"), gets: {
      "/api/tactics/packs/hangingPiece": route => route.fulfill({ json: { revision: intent.revision, packs: [] } }),
    },
      posts: { "/api/tactics/plays": route => route.fulfill({ json: fixture.pack }) } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      const database = "tempo-puzzle-command-journal";
      const key = ["tactics", dataset, "start", intent.request];
      await writeStudyJournal(page, "pending", key, retained, database);
      await page.evaluate(command => sessionStorage.setItem("tempo.lichess.v1.tactics", JSON.stringify(command)), predecessor);
      await button(page, "Tactics").click();
      await page.getByRole("alert").filter({ hasText: "Saved puzzle starts disagree" }).waitFor();
      assert.deepEqual(await readStudyJournal(page, "pending", key, database), retained);
      assert.deepEqual(await page.evaluate(() => JSON.parse(sessionStorage.getItem("tempo.lichess.v1.tactics"))), predecessor);
      assert.deepEqual(writes, []);
    });
  }],
  ["tactics_browse_while_saved_play_read_is_held", async (browser, surface) => {
    const revision = "feedback-v1";
    const started = Promise.withResolvers();
    const finish = Promise.withResolvers();
    const fixture = { card: single(singleResult()),
      session: { dataset, revision, play: 11, theme: "hangingPiece", band: null }, gets: {
        "/api/tactics/plays/11": async route => {
          started.resolve();
          await finish.promise;
          return route.fulfill({ json: puzzle(nb4, 0, null, "first") });
        },
        "/api/tactics/packs": route => route.fulfill({ json: { dataset, revision, themes: [{ key: "hangingPiece" }] } }),
        "/api/tactics/packs/hangingPiece": route => route.fulfill({ json: { revision,
          packs: [{ band: 1000, ceiling: 1100, done: 0 }] } }),
        "/api/tactics/packs/hangingPiece/1000": route => route.fulfill({ json: { revision, puzzles: [] } }),
      } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await button(page, "Tactics").click();
      try {
        await started.promise;
        const band = page.getByRole("button", { name: /^1000–1100/ });
        await band.and(page.locator(":enabled")).waitFor({ timeout: 800 });
        assert.equal(await page.getByRole("heading", { name: "Lichess puzzle" }).count(), 0);
        await band.click();
        assert.equal(await band.getAttribute("aria-expanded"), "true");
      } finally {
        finish.resolve();
      }
      assert.deepEqual(writes, []);
    });
  }],
  ...[false, true].map(retained => [`tactics_failed_saved_read_${retained ? "recovers_existing_start_reply" : "permits_new_play"}`, async (browser, surface) => {
    const revision = "feedback-v1";
    const next = { ...puzzle(nb4, 0, null, "first"), play: 12, puzzle: "next-puzzle" };
    const intent = { ...moveIntent(), play: next.play };
    const moving = Promise.withResolvers();
    const finishMove = Promise.withResolvers();
    const fixture = { card: single(singleResult()), next,
      session: { dataset, revision, play: 11, theme: "hangingPiece", band: null }, gets: {
        "/api/tactics/plays/11": route => route.fulfill({ status: 503, json: { error: "Saved play was unavailable" } }),
        "/api/tactics/plays/12": route => route.fulfill({ json: fixture.next }),
        "/api/tactics/packs": route => route.fulfill({ json: { dataset, revision, themes: [{ key: "hangingPiece" }] } }),
        "/api/tactics/packs/hangingPiece": route => route.fulfill({ json: { revision,
          packs: [{ band: 1000, ceiling: 1100, done: 0 }] } }),
        "/api/tactics/packs/hangingPiece/1000": route => route.fulfill({ json: { revision,
          puzzles: [{ puzzle: next.puzzle, rating: 1000, done: false, resume: false }] } }),
      }, posts: {
        "/api/tactics/plays": route => route.fulfill({ json: next }),
        "/api/tactics/plays/move": async (route, posted) => {
          assert.deepEqual(posted, intent);
          if (retained) { moving.resolve(); await finishMove.promise; }
          fixture.next = { ...next, ...puzzle(nb4, 0, "Again", "first"), play: next.play, puzzle: next.puzzle };
          return route.fulfill({ json: { ...fixture.next, before_fen: nb4.fen } });
        },
      } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await page.evaluate(() => {
        crypto.randomUUID ??= () => "12345678-1234-1234-1234-123456789014";
      });
      await button(page, "Tactics").click();
      await page.getByRole("alert").filter({ hasText: "Saved play was unavailable" }).waitFor();
      await page.getByRole("button", { name: /^1000–1100/ }).click();
      if (retained) {
        await writeStudyJournal(page, "pending", ["tactics", dataset, "move", next.play, 0, "reveal"],
          { kind: "move", intent }, "tempo-puzzle-command-journal");
      }
      await button(page, "Play next puzzle").click();
      if (!retained) await button(page, "Reveal answer").click();
      else {
        try {
          await moving.promise;
          await button(page, "Back to pack").and(page.locator(":enabled")).waitFor();
          await button(page, "Reveal answer").and(page.locator(":disabled")).waitFor();
        } finally {
          finishMove.resolve();
        }
      }
      await feedback(page, nb4, 0);
      assert.equal(writes.length, 2);
      assert.equal(writes[0][0], "/api/tactics/plays");
      assert.deepEqual(writes[1], ["/api/tactics/plays/move", intent]);
    });
  }]),
  ...[false, true].map(leave => [leave ? "tactics_browse_while_resumed_move_is_held"
    : "tactics_resuming_same_play_recovers_its_retained_move_during_held_read", async (browser, surface) => {
    const revision = "feedback-v1";
    const firstRead = Promise.withResolvers();
    const finishRead = Promise.withResolvers();
    const sent = Promise.withResolvers();
    const finishMove = Promise.withResolvers();
    let readsOfPlay = 0;
    const fixture = { card: single(singleResult()), pack: puzzle(nb4, 0, null, "first"),
      session: { dataset, revision, play: 11, theme: "hangingPiece", band: null }, gets: {
        "/api/tactics/plays/11": async route => {
          if (++readsOfPlay === 1) { firstRead.resolve(); await finishRead.promise; }
          return route.fulfill({ json: fixture.pack });
        },
        "/api/tactics/plays": route => route.fulfill({ json: [{ play: 11, puzzle: "feedback-puzzle" }] }),
        "/api/tactics/packs": route => route.fulfill({ json: { dataset, revision, themes: [{ key: "hangingPiece" }] } }),
        "/api/tactics/packs/hangingPiece": route => route.fulfill({ json: { revision,
          packs: [{ band: 1000, ceiling: 1100, done: 0 }] } }),
        "/api/tactics/packs/hangingPiece/1000": route => route.fulfill({ json: { revision,
          puzzles: [{ puzzle: "feedback-puzzle", rating: 1000, done: false, resume: true }] } }),
      }, posts: { "/api/tactics/plays/move": async (route, posted) => {
        assert.deepEqual(posted, moveIntent());
        sent.resolve();
        await finishMove.promise;
        fixture.pack = puzzle(nb4, 0, "Again", "first");
        return route.fulfill({ json: { ...fixture.pack, before_fen: nb4.fen } });
      } } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      const database = "tempo-puzzle-command-journal";
      const key = ["tactics", dataset, "move", 11, 0, "reveal"];
      await writeStudyJournal(page, "pending", key, { kind: "move", intent: moveIntent() }, database);
      const band = page.getByRole("button", { name: /^1000–1100/ });
      await button(page, "Tactics").click();
      try {
        await firstRead.promise;
        await page.getByText("In progress", { exact: true }).click();
        await button(page, "Resume feedback-puzzle").click();
        await button(page, "Reveal answer").and(page.locator(":disabled")).waitFor();
        await sent.promise;
        if (leave) {
          await button(page, "Back to packs").click();
          await band.click();
          await button(page, "Resume puzzle").and(page.locator(":enabled")).waitFor();
        }
        assert.deepEqual(writes, [["/api/tactics/plays/move", moveIntent()]]);
      } finally {
        finishRead.resolve();
        finishMove.resolve();
      }
      if (leave) {
        await waitForJournalAcknowledgement(page, "pending", key, database);
        assert.equal(await band.getAttribute("aria-expanded"), "true");
        assert.equal(await page.getByRole("heading", { name: "Lichess puzzle" }).count(), 0);
        assert.equal(readsOfPlay, 2);
      } else await feedback(page, nb4, 0);
      assert.deepEqual(writes, [["/api/tactics/plays/move", moveIntent()]]);
    });
  }]),
  ["tactics_admits_only_one_move_for_the_displayed_decision", async (browser, surface) => {
    const intent = moveIntent(0, "c2a3");
    const fixture = { card: single(singleResult()), pack: puzzle(nb4, 0, null, "first"),
      session: { dataset, play: 11, revision: "feedback-v1", theme: "mix", band: null }, posts: {
        "/api/tactics/plays/move": (route, played) => {
          if (played.played !== intent.played) return route.fulfill({ status: 503, json: { error: "Competing move" } });
          fixture.pack = puzzle(nb4, 0, "Again", "first");
          return route.fulfill({ json: { ...fixture.pack, before_fen: nb4.fen } });
        },
      } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await button(page, "Tactics").click();
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await writeStudyJournal(page, "pending", ["tactics", dataset, "move", 11, 0, intent.played],
        { kind: "move", intent }, "tempo-puzzle-command-journal");
      await button(page, "Reveal answer").click();
      await page.getByRole("alert").filter({ hasText: "already saved" }).waitFor();
      assert.deepEqual(writes, []);
      await button(page, "Retry").click();
      await feedback(page, nb4, 0);
      assert.deepEqual(writes, [["/api/tactics/plays/move", intent]]);
    });
  }],
  ...["request", "legacy", "sweep"].map(source => [`tactics_checks_play_discovered_by_${source}_recovery`, async (browser, surface) => {
    const revision = "feedback-v1";
    const running = Promise.withResolvers();
    const finishStart = Promise.withResolvers();
    const moving = Promise.withResolvers();
    const finishMove = Promise.withResolvers();
    const start = { dataset, revision, puzzle: "feedback-puzzle", practice: false,
      request: "12345678-1234-1234-1234-123456789016" };
    const moved = { ...moveIntent(), play: 12 };
    const command = { kind: "move", intent: moved };
    const fixture = { card: single(singleResult()), pack: { ...puzzle(nb4, 0, null, "first"), play: moved.play },
      session: source === "sweep" ? null : { dataset, revision, play: null, theme: "mix", band: null, request: start.request },
      gets: { "/api/tactics/plays/12": route => route.fulfill({ json: fixture.pack }) }, posts: {
        "/api/tactics/plays": async (route, intent) => {
          assert.deepEqual(intent, start);
          running.resolve();
          await finishStart.promise;
          return route.fulfill({ json: fixture.pack });
        },
        "/api/tactics/plays/move": async (route, intent) => {
          assert.deepEqual(intent, moved);
          moving.resolve();
          await finishMove.promise;
          fixture.pack = { ...puzzle(nb4, 0, "Again", "first"), play: moved.play };
          return route.fulfill({ json: { ...fixture.pack, before_fen: nb4.fen } });
        },
      } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      const database = "tempo-puzzle-command-journal";
      const expected = [["/api/tactics/plays", start], ["/api/tactics/plays/move", moved]];
      const compareEndpoint = ([left], [right]) => left.localeCompare(right);
      const key = ["tactics", dataset, "move", moved.play, 0, "reveal"];
      await writeStudyJournal(page, "pending", ["tactics", dataset, "start", start.request], { kind: "start", intent: start }, database);
      if (source === "request") await writeStudyJournal(page, "pending", key, command, database);
      if (source === "legacy") await page.evaluate(value => sessionStorage.setItem("tempo.lichess.v1.tactics", JSON.stringify(value)), command);
      await button(page, "Tactics").click();
      try {
        await running.promise;
        if (source === "sweep") await writeStudyJournal(page, "pending", key, command, database);
        finishStart.resolve();
        await button(page, "Reveal answer").and(page.locator(":disabled")).waitFor();
        await moving.promise;
        assert.deepEqual([...writes].sort(compareEndpoint), expected);
      } finally {
        finishStart.resolve();
        finishMove.resolve();
      }
      await feedback(page, nb4, 0);
      assert.deepEqual([...writes].sort(compareEndpoint), expected);
    });
  }]),
  ["tactics_holds_next_puzzle_until_the_accepted_again_play_is_read", async (browser, surface) => {
    const revision = "feedback-v1";
    const again = puzzle(nb4, 0, "Again", "first");
    const successor = { ...puzzle(nb4, 0, null, "first"), play: 12, puzzle: "next-puzzle" };
    const retryEntered = Promise.withResolvers();
    const releaseRetry = Promise.withResolvers();
    let addressedReads = 0;
    const fixture = { card: single(singleResult()), gets: {
      "/api/tactics/packs": route => route.fulfill({ json: { dataset, revision, themes: [{ key: "hangingPiece" }] } }),
      "/api/tactics/packs/hangingPiece": route => route.fulfill({ json: {
        revision, packs: [{ band: 1000, ceiling: 1100, done: 0 }],
      } }),
      "/api/tactics/packs/hangingPiece/1000": route => route.fulfill({ json: { revision, puzzles: [
        { puzzle: again.puzzle, rating: 1000, done: false, resume: true },
        { puzzle: successor.puzzle, rating: 1010, done: false, resume: false },
      ] } }),
      "/api/tactics/plays/11": async route => {
        if (++addressedReads === 1) return route.fulfill({ status: 503, json: { error: "Position unavailable" } });
        retryEntered.resolve();
        await releaseRetry.promise;
        return route.fulfill({ json: again });
      },
      "/api/tactics/plays/12": route => route.fulfill({ json: successor }),
    }, posts: {
      "/api/tactics/plays": (route, intent) => {
        assert.ok([again.puzzle, successor.puzzle].includes(intent.puzzle));
        return route.fulfill({ json: intent.puzzle === again.puzzle ? again : successor });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await button(page, "Tactics").click();
      await page.getByRole("button", { name: /^1000–1100/ }).click();
      await button(page, "Resume puzzle").click();
      const warning = page.getByRole("alert").filter({ hasText: "Position unavailable" });
      await warning.waitFor();
      const next = button(page, "Next puzzle");
      const first = writes[0][1];
      await waitForJournalAcknowledgement(page, "pending", ["tactics", dataset, "start", first.request],
        "tempo-puzzle-command-journal");
      await button(page, "Back to pack").and(page.locator(":enabled")).waitFor();
      await next.and(page.locator(":disabled")).waitFor();
      assert.deepEqual(writes, [["/api/tactics/plays", first]]);
      try {
        await warning.getByRole("button", { name: "Retry" }).click();
        await retryEntered.promise;
        await next.and(page.locator(":disabled")).waitFor();
        await button(page, "Back to pack").and(page.locator(":enabled")).waitFor();
        assert.deepEqual(writes, [["/api/tactics/plays", first]]);
      } finally {
        releaseRetry.resolve();
      }
      await next.and(page.locator(":enabled")).click();
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      assert.equal(addressedReads, 2);
      assert.equal(writes.length, 2);
      const [endpoint, second] = writes[1];
      assert.equal(endpoint, "/api/tactics/plays");
      assert.notEqual(second.request, first.request);
      assert.deepEqual(second, { ...first, puzzle: successor.puzzle, request: second.request });
    });
  }],
  ...[false, true].map(afterAgain => [`tactics_retry_lost_start_from_${afterAgain ? "again" : "pack"}`, async (browser, surface) => {
    const revision = "feedback-v1";
    const successor = { ...puzzle(nb4, 0, null, "first"), play: 12, puzzle: "next-puzzle" };
    let accepted;
    const fixture = { card: single(singleResult()), pack: puzzle(nb4, 0, "Again", "first"),
      session: afterAgain ? { dataset, revision, play: 11, theme: "hangingPiece", band: 1000 } : null,
      gets: {
        "/api/tactics/plays/12": route => route.fulfill({ json: successor }),
        "/api/tactics/packs": route => route.fulfill({ json: { dataset, revision, themes: [{ key: "hangingPiece" }] } }),
        "/api/tactics/packs/hangingPiece": route => route.fulfill({ json: { revision,
          packs: [{ band: 1000, ceiling: 1100, done: 1 }] } }),
        "/api/tactics/packs/hangingPiece/1000": route => route.fulfill({ json: { revision, puzzles: [
          { puzzle: "feedback-puzzle", rating: 1000, done: true, resume: false },
          { puzzle: successor.puzzle, rating: 1010, done: false, resume: false },
        ] } }),
      }, posts: { "/api/tactics/plays": (route, intent) => {
        assert.equal(intent.puzzle, successor.puzzle);
        if (!accepted) {
          accepted = intent;
          return route.abort();
        }
        assert.deepEqual(intent, accepted);
        return route.fulfill({ json: successor });
      } } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await button(page, "Tactics").click();
      if (!afterAgain) await page.getByRole("button", { name: /^1000–1100/ }).click();
      const action = button(page, afterAgain ? "Next puzzle" : "Play next puzzle");
      await action.click();
      await button(page, "Retry").waitFor();
      await action.and(page.locator(":disabled")).waitFor();
      if (afterAgain) await button(page, "Back to pack").click();
      await button(page, "Play next puzzle").and(page.locator(":disabled")).waitFor();
      await page.getByRole("button", { name: /^Puzzle 2 / }).and(page.locator(":disabled")).waitFor();
      const db = "tempo-puzzle-command-journal";
      const key = ["tactics", dataset, "start", accepted.request];
      assert.deepEqual(await readStudyJournal(page, "pending", key, db), { kind: "start", intent: accepted });
      assert.deepEqual(writes, [["/api/tactics/plays", accepted]]);
      await button(page, "Retry").click();
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await waitForJournalAcknowledgement(page, "pending", key, db);
      assert.deepEqual(writes, [accepted, accepted].map(intent => ["/api/tactics/plays", intent]));
    });
  }]),
  ...[false, true].map(churn => [`tactics_${churn ? "bounds_activated_move_chain" : "checks_redirected_move_decision"}`, async (browser, surface) => {
    const revision = "feedback-v1";
    const route = churn ? { ...longer, moves: [...longer.moves, "a7a6", "b5a4", "g8f6"] } : longer;
    const steps = churn ? [0, 2, 4, 6] : [0, 2];
    const intents = steps.map((step, index) => moveIntent(step, index === steps.length - 1 ? null : route.moves[step]));
    const revealing = Promise.withResolvers();
    const finish = Promise.withResolvers();
    const fixture = { card: single(singleResult()), pack: puzzle(route, 0, null, "first"),
      session: { dataset, revision, play: 11, theme: "mix", band: null }, posts: {
        "/api/tactics/plays/move": async (intercepted, intent) => {
          assert.deepEqual(intent, intents[steps.indexOf(intent.step)]);
          if (intent.played === null) {
            revealing.resolve();
            await finish.promise;
            fixture.pack = puzzle(route, intent.step, "Again", "first");
          } else {
            fixture.pack = puzzle(route, intent.step + 2, null, "first");
          }
          return intercepted.fulfill({ json: { ...fixture.pack, before_fen: position(route, intent.step).fen() } });
        },
      } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      const database = "tempo-puzzle-command-journal";
      const key = intent => ["tactics", dataset, "move", 11, intent.step, intent.played ?? "reveal"];
      const expected = intents.map(intent => ["/api/tactics/plays/move", intent]);
      for (const intent of intents) await writeStudyJournal(page, "pending", key(intent), { kind: "move", intent }, database);
      await button(page, "Tactics").click();
      try {
        if (churn) {
          await page.getByRole("alert").filter({ hasText: "The puzzle kept changing" }).waitFor();
          assert.deepEqual(writes, expected.slice(0, -1));
          const retained = intents.at(-1);
          assert.deepEqual(await readStudyJournal(page, "pending", key(retained), database), { kind: "move", intent: retained });
          await button(page, "Reveal answer").and(page.locator(":disabled")).waitFor();
          await button(page, "Retry").click();
        }
        await revealing.promise;
        await button(page, "Reveal answer").and(page.locator(":disabled")).waitFor();
        await page.waitForTimeout(150);
        assert.equal(await button(page, "Reveal answer").isDisabled(), true);
        assert.deepEqual(writes, expected);
      } finally {
        finish.resolve();
      }
      await feedback(page, route, steps.at(-1));
      assert.deepEqual(writes, expected);
    });
  }]),
  ["tactics_checks_the_current_move_after_retrying_a_failed_play_read", async (browser, surface) => {
    const oldIntent = moveIntent(0, longer.moves[0]);
    const redirected = moveIntent(2);
    const resumed = Promise.withResolvers();
    const finish = Promise.withResolvers();
    let playReads = 0;
    const fixture = { card: single(singleResult()), pack: puzzle(longer, 0, null, "first"),
      session: { dataset, play: 11, revision: "feedback-v1", theme: "mix", band: null },
      gets: { "/api/tactics/plays/11": route => {
        if (++playReads === 2) return route.fulfill({ status: 503, json: { error: "The updated puzzle was unavailable" } });
        return route.fulfill({ json: fixture.pack });
      } },
      posts: { "/api/tactics/plays/move": async (route, posted) => {
        if (posted.step === 0) {
          assert.deepEqual(posted, oldIntent);
          fixture.pack = puzzle(longer, 2, null, "first");
        } else {
          assert.deepEqual(posted, redirected);
          resumed.resolve();
          await finish.promise;
          fixture.pack = puzzle(longer, 2, "Again", "first");
        }
        return route.fulfill({ json: { ...fixture.pack, before_fen: position(longer, posted.step).fen() } });
      } },
    };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      const database = "tempo-puzzle-command-journal";
      const key = intent => ["tactics", dataset, "move", 11, intent.step, intent.played ?? "reveal"];
      for (const intent of [oldIntent, redirected]) {
        await writeStudyJournal(page, "pending", key(intent), { kind: "move", intent }, database);
      }
      await button(page, "Tactics").click();
      try {
        await page.getByRole("alert").filter({ hasText: "The updated puzzle was unavailable" }).waitFor();
        await waitForJournalAcknowledgement(page, "pending", key(oldIntent), database);
        await button(page, "Retry").click();
        await Promise.race([resumed.promise, page.waitForTimeout(1500).then(() =>
          assert.fail("Retry did not deliver the saved Move for the currently issued step"))]);
        await button(page, "Reveal answer").and(page.locator(":disabled")).waitFor();
        await page.waitForTimeout(100);
        assert.equal(await button(page, "Reveal answer").isDisabled(), true);
        assert.deepEqual(writes, [oldIntent, redirected].map(intent => ["/api/tactics/plays/move", intent]));
      } finally {
        finish.resolve();
      }
      await feedback(page, longer, redirected.step);
      assert.equal(playReads, 4);
      assert.deepEqual(writes, [oldIntent, redirected].map(intent => ["/api/tactics/plays/move", intent]));
    });
  }],
  ["tactics_retries_failed_redirected_activation", async (browser, surface) => {
    const oldIntent = moveIntent();
    const redirected = moveIntent(2);
    const oldDelivery = Promise.withResolvers();
    const finishOld = Promise.withResolvers();
    let redirectedDeliveries = 0;
    const fixture = { card: single(singleResult()), pack: puzzle(longer, 0, null, "first"),
      session: { dataset, play: 11, revision: "feedback-v1", theme: "mix", band: null }, posts: {
        "/api/tactics/plays/move": async (route, intent) => {
          if (intent.step === oldIntent.step) {
            assert.deepEqual(intent, oldIntent);
            oldDelivery.resolve();
            await finishOld.promise;
            fixture.pack = puzzle(longer, redirected.step, null, "first");
            return route.fulfill({ status: 409, json: { code: "stale_attempt" } });
          }
          assert.deepEqual(intent, redirected);
          if (++redirectedDeliveries === 1) {
            return route.fulfill({ status: 503, json: { error: "Redirected move delivery failed" } });
          }
          fixture.pack = puzzle(longer, redirected.step, "Again", "first");
          return route.fulfill({ json: { ...fixture.pack, before_fen: position(longer, redirected.step).fen() } });
        },
      } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await button(page, "Tactics").click();
      await button(page, "Reveal answer").click();
      try {
        await oldDelivery.promise;
        await writeStudyJournal(page, "pending", ["tactics", dataset, "move", 11, redirected.step, "reveal"],
          { kind: "move", intent: redirected }, "tempo-puzzle-command-journal");
      } finally {
        finishOld.resolve();
      }
      await page.getByRole("alert").filter({ hasText: "Redirected move delivery failed" }).waitFor();
      await boardMatches(page, position(longer, redirected.step));
      await button(page, "Reveal answer").and(page.locator(":disabled")).waitFor();
      const deliveries = [oldIntent, redirected].map(intent => ["/api/tactics/plays/move", intent]);
      assert.deepEqual(writes, deliveries);
      await button(page, "Retry").click();
      await feedback(page, longer, redirected.step);
      assert.deepEqual(writes, [...deliveries, deliveries[1]]);
    });
  }],
  ...["Good", "Again"].map(rating => [`tactics_holds_exact_pending_successor_after_${rating.toLowerCase()}`, async (browser, surface) => {
    const revision = "feedback-v1";
    const started = Promise.withResolvers();
    const finish = Promise.withResolvers();
    const members = Promise.withResolvers();
    const intent = { dataset, revision, puzzle: "next-puzzle", practice: false,
      request: "12345678-1234-1234-1234-123456789013" };
    const successor = { ...puzzle(nb4, 0, null, "first"), play: 12, puzzle: intent.puzzle };
    const fixture = { card: single(singleResult()), pack: puzzle(nb4, rating === "Good" ? 1 : 0, rating, "first"),
      session: { dataset, revision, play: 11, theme: "hangingPiece", band: 1000, request: intent.request }, gets: {
        "/api/tactics/plays/12": route => route.fulfill({ json: successor }),
        "/api/tactics/packs": route => route.fulfill({ json: { dataset, revision, themes: [{ key: "hangingPiece" }] } }),
        "/api/tactics/packs/hangingPiece": route => route.fulfill({ json: { revision,
          packs: [{ band: 1000, ceiling: 1100, done: 1 }] } }),
        "/api/tactics/packs/hangingPiece/1000": async route => {
          await route.fulfill({ json: { revision, puzzles: [
            { puzzle: "feedback-puzzle", rating: 1000, done: true, resume: false },
            { puzzle: intent.puzzle, rating: 1010, done: false, resume: false },
          ] } });
          members.resolve();
        },
      }, posts: { "/api/tactics/plays": async (route, posted) => {
        if (posted.request !== intent.request) return route.fulfill({ status: 503, json: { error: "Competing Start" } });
        assert.deepEqual(posted, intent);
        started.resolve();
        await finish.promise;
        return route.fulfill({ json: successor });
      } } };
    await mounted(browser, surface, fixture, async ({ page, writes, reads }) => {
      await page.evaluate(() => {
        crypto.randomUUID ??= () => "12345678-1234-1234-1234-123456789015";
      });
      await writeStudyJournal(page, "pending", ["tactics", dataset, "start", intent.request],
        { kind: "start", intent }, "tempo-puzzle-command-journal");
      await button(page, "Tactics").click();
      try {
        await started.promise;
        await status(page, rating).waitFor();
        await members.promise;
        await button(page, "Back to pack").and(page.locator(":enabled")).waitFor();
        if (rating === "Good") await page.waitForTimeout(1050);
        else await button(page, "Next puzzle").and(page.locator(":disabled")).waitFor();
        assert.deepEqual(writes, [["/api/tactics/plays", intent]]);
      } finally {
        finish.resolve();
      }
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      assert.equal(reads.filter(read => read === "/api/tactics/plays/12").length, 1);
      assert.deepEqual(writes, [["/api/tactics/plays", intent]]);
    });
  }]),
  ...["Good", null].map(rating => [`opening_return_to_route_${rating ?? "ungraded"}`, async (browser, surface) => {
    const card = { dataset, attempt: 7, kind: "opening", activity_mode: "opening_line",
      color: "white", fen: nb4.fen, legal: legal(nb4.fen), result: null,
      opening: { run: 7, repertoire_label: "Test repertoire", revision: 1, phase: "correction", index: 0, prompts: 2,
        role: null, guide: "c2b4", assessment: rating ? 23 : null,
        feedback: { before: nb4.fen, correct: true, moves: [], shown: "c2b4", rating } } };
    await mounted(browser, surface, { card }, async ({ page, writes }) => {
      await status(page, rating ?? "Accepted reply").waitFor();
      await page.getByText("Your repertoire move is Nb4.", { exact: true }).waitFor();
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
  ...[false, true].map(resume => [resume ? "keyboard_blind_recall_resume_leave" : "keyboard_blind_recall", async (browser, surface) => {
    const card = openingCard(new Chess().fen(), "scheduled");
    card.opening.prompts = 1;
    const route = { fen: card.fen, moves: ["e2e4"] };
    const played = openingSuccess(card, route);
    const accepted = { ...played, opening: {
      ...played.opening, phase: "complete", assessment: 22,
      feedback: { ...played.opening.feedback, rating: "Good" },
    } };
    let exhausted = false;
    let leaves = 0;
    const fixture = { card, counts: route => route.fulfill({ json: {
      dataset, day: "2026-12-01", new: 0, reviews: exhausted ? 0 : 1,
      preparing: false, opening_order: "standard",
    } }), posts: {
      "/api/study/opening-line": (intercepted, intent) => {
        if (intent.action.kind === "play") fixture.card = accepted;
        if (intent.action.kind === "leave" && ++leaves === 1 && resume) return intercepted.abort();
        return intercepted.fulfill({ json: { ...intent, view: intent.action.kind === "leave" ? null : accepted } });
      },
      "/api/study/next": intercepted => {
        exhausted = true;
        return intercepted.fulfill({ json: null });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes, reads }) => {
      await page.getByText("Your move", { exact: true }).waitFor();
      const help = page.getByText("Looking for a game miss?", { exact: true });
      if (!surface.mobile) {
        const [boardBox, panelBox, noteBox] = await Promise.all([
          page.locator("cg-board").boundingBox(), page.locator(".study-panel").boundingBox(),
          page.locator(".study-board-note").boundingBox(),
        ]);
        assert.ok(boardBox.x + boardBox.width <= panelBox.x && panelBox.x === noteBox.x &&
          panelBox.y + panelBox.height <= noteBox.y, "Desktop keeps game help under the controls beside the board");
      }
      await help.click();
      await page.getByText(/once the repertoire answer is visible/).waitFor();
      assert.ok(!reads.includes("/api/study/game-departure"), "Help cannot read or disclose a game cue before an answer");
      assert.deepEqual(writes, []);
      await help.click();
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      assert.equal(await page.getByText("Play e4", { exact: true }).count(), 0);
      const board = page.getByRole("group", { name: "Interactive chessboard" });
      await board.focus();
      for (let i = 0; i < 4; i++) await page.keyboard.press("ArrowRight");
      await page.keyboard.press("ArrowUp");
      await page.keyboard.press("Space");
      await page.keyboard.press("ArrowUp");
      await page.keyboard.press("ArrowUp");
      await page.keyboard.press("Enter");
      await status(page, "Good").waitFor();
      assert.deepEqual(writes[0], ["/api/study/opening-line", {
        dataset, run: 7, revision: 0, action: { kind: "play", movement: "e2e4" },
      }]);
      if (resume) {
        await button(page, "Retry").waitFor();
        await page.reload();
      }
      await status(page, "No study cards are ready now.").waitFor();
      const toast = page.locator(".ui-toast-message").filter({ hasText: /^Practiced e4$/ });
      await toast.waitFor({ timeout: 2000 });
      const leave = ["/api/study/opening-line", { dataset, run: 7, revision: 1, action: { kind: "leave" } }];
      assert.deepEqual(writes.slice(1), [
        leave, ...(resume ? [leave] : []), ["/api/study/next", { dataset, after: null }],
      ]);
    });
  }]),
  ...["Enter", "Space"].map(key => [`keyboard_teach_promotion_${key.toLowerCase()}`, async (browser, surface) => {
    const fen = "4k3/8/8/8/8/8/p6K/8 b - - 0 1";
    const card = { ...openingCard(fen, "teach"), color: "black" };
    card.opening.guide = "a2a1q";
    card.opening.prompts = 1;
    const fixture = { card, posts: {
      "/api/study/opening-line": (route, intent) => {
        const view = { ...card, legal: [], fen: play(new Chess(fen), "a2a1q").after,
          opening: { ...card.opening, revision: 1, role: null, phase: "complete", guide: undefined,
            assessment: 23, feedback: { before: fen, correct: true, moves: ["a2a1q"], shown: null, rating: "Good" } } };
        return route.fulfill({ json: { ...intent, view } });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await page.getByText("Play a1=Q", { exact: true }).waitFor();
      assert.equal(await button(page, "Reveal answer").count(), 0);
      const board = page.getByRole("group", { name: "Interactive chessboard" });
      await board.focus();
      for (let i = 0; i < 7; i++) await page.keyboard.press("ArrowRight");
      for (let i = 0; i < 6; i++) await page.keyboard.press("ArrowUp");
      await page.keyboard.press("Enter");
      await page.keyboard.press("ArrowUp");
      await page.keyboard.down(key);
      const queen = button(page, "Queen");
      await queen.waitFor();
      assert.ok(await queen.evaluate(element => document.activeElement === element));
      assert.deepEqual(writes, [], "Selecting a destination does not submit a promotion");
      await page.evaluate(() => {
        window.promotionClicks = 0;
        document.addEventListener("click", event => {
          if (event.target.closest('[aria-label="Piece to promote to"]')) window.promotionClicks++;
        }, true);
      });
      await page.keyboard.down(key);
      await page.keyboard.up(key);
      assert.equal(await page.evaluate(() => window.promotionClicks), 0, "A held board key cannot click the promoted piece");
      assert.ok(await queen.evaluate(element => document.activeElement === element));
      assert.deepEqual(writes, []);
      await page.keyboard.press(key);
      await status(page, "Good").waitFor();
      assert.deepEqual(writes[0], ["/api/study/opening-line", {
        dataset, run: 7, revision: 0, action: { kind: "play", movement: "a2a1q" },
      }]);
    });
  }]),
  ...["teach", "correction"].map(mode => [`departure_promotion_${mode}`, async (browser, surface) => {
    const fen = "4k3/8/8/8/8/8/p6K/8 b - - 0 1";
    const guided = mode === "teach";
    const card = { dataset, attempt: 7, kind: "opening", activity_mode: "opening_line", title: "Promotions",
      color: "black", fen, legal: legal(fen), result: null,
      opening: { run: 7, repertoire_label: "Promotions", revision: guided ? 0 : 1,
        index: 0, prompts: 1, phase: guided ? "prompt" : "correction",
        role: guided ? "teach" : null, guide: "a2a1q", assessment: guided ? null : 23,
        feedback: guided ? null : { before: fen, correct: false, moves: [], shown: "a2a1q", rating: "Again" } } };
    await mounted(browser, surface, { card, departure: route =>
      route.fulfill({ json: { day: "2026-11-24", movement: "a2a1n" } }) }, async ({ page, writes }) => {
      await page.getByText(guided ? "Play a1=Q" : "Your repertoire move is a1=Q.", { exact: true }).waitFor();
      assert.equal(await button(page, "Reveal answer").count(), 0);
      await page.locator(".study-action").getByText("You played a1=N here in your November 24, 2026 game.").waitFor();
      await page.locator('svg.cg-shapes g[cgHash*="a1,red"] circle').waitFor({ state: "attached" });
      const lines = await page.locator('svg.cg-shapes g[cgHash*="a2,a1,"] line').evaluateAll(elements =>
        elements.map(line => ({
          stroke: line.getAttribute("stroke"), width: Number(line.getAttribute("stroke-width")),
          endpoints: ["x1","y1","x2","y2"].map(attr => line.getAttribute(attr)),
        })));
      assert.deepEqual(lines.map(l => l.stroke), [guided ? "#d0a83f" : "#4f8a59", "#b45f50"],
        "The prepared stroke must paint behind the historical stroke");
      assert.deepEqual(lines[0].endpoints, lines[1].endpoints);
      assert.ok(lines[1].width > 0 && lines[1].width <= lines[0].width * 0.6,
        "Both colors must remain visible along the shared arrow");
      assert.deepEqual(writes, []);
    });
  }]),
  ["black_departure_same_destination", async (browser, surface) => {
    const fen = "4k3/8/8/1r2r3/8/8/8/K7 b - - 0 1";
    const card = { dataset, attempt: 7, kind: "opening", activity_mode: "opening_line", title: "Rooks",
      color: "black", fen, legal: legal(fen), result: null,
      opening: { run: 7, repertoire_label: "Rooks", revision: 0, phase: "prompt", index: 0, prompts: 1,
        role: "teach", guide: "b5d5", assessment: null, feedback: null } };
    let reads = 0;
    await mounted(browser, surface, { card, departure: route => ++reads === 1
      ? route.fulfill({ json: { day: "2026-11-24", movement: "e5d5" } })
      : route.fulfill({ status: 503, json: { error: "Unavailable" } }) }, async ({ page, writes }) => {
      await page.getByText("Play Rbd5", { exact: true }).waitFor();
      assert.equal(await button(page, "Reveal answer").count(), 0);
      const note = page.getByText("You played Red5 here in your November 24, 2026 game.");
      await note.waitFor();
      for (const [shape, element] of [["b5,d5,yellow","line"], ["e5,d5,red","line"], ["d5,red","circle"]])
        await page.locator(`svg.cg-shapes g[cgHash*="${shape}"] ${element}`).waitFor({ state: "attached" });
      await note.waitFor({ state: "hidden", timeout: 8000 });
      await page.getByText("Play Rbd5", { exact: true }).waitFor();
      assert.equal(await button(page, "Reveal answer").count(), 0);
      assert.deepEqual(writes, []);
    });
  }],
  ["tactics_packs_stack_in_compact_landscape", async (browser, surface) => {
    await mounted(browser, surface, { card: single(), openTactics: true }, async ({ page, writes }) => {
      await button(page, "Tactics").click();
      const packs = page.getByRole("region", { name: "Puzzle packs", exact: true });
      const board = await packs.locator("cg-board").boundingBox();
      const details = await packs.locator(".study-panel").boundingBox();
      assert.ok(board && details && details.y >= board.y + board.height,
        JSON.stringify({ board, details }));
      assert.deepEqual(writes, []);
    });
  }, { width: 844, height: 390 }],
  ["study_add_more_crosses_desktop_breakpoint", async (browser, surface) => {
    if (surface.mobile) return;
    let request;
    const receipt = Promise.withResolvers();
    const fixture = { card: single(), gets: {}, posts: {
      "/api/study/add-new": (route, intent) => {
        request = intent.request;
        fixture.gets["/api/study/add-new/" + request] = async lookup => {
          await receipt.promise;
          return lookup.fulfill({ json: { status: "added", added: 2 } });
        };
        return route.fulfill({ json: { status: "pending" } });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      const addMore = button(page, "Add more").and(page.locator(":enabled"));
      await addMore.focus();
      await page.keyboard.press("Enter");
      const input = page.getByLabel("Extra cards today");
      await input.fill("2");
      await input.focus();
      await page.setViewportSize({ width: 700, height: 650 });
      assert.equal(await input.count(), 1, "Crossing to compact keeps the open form");
      assert.equal(await input.inputValue(), "2");
      assert.ok(await input.evaluate(field => document.activeElement === field));
      await page.setViewportSize({ width: 1280, height: 900 });
      assert.equal(await input.inputValue(), "2");
      assert.ok(await input.evaluate(field => document.activeElement === field));
      const [pending] = await Promise.all([
        page.waitForResponse(reply => reply.url() === origin + "/api/study/add-new"),
        page.keyboard.press("Enter"),
      ]);
      assert.deepEqual(await pending.json(), { status: "pending" });
      const lookup = page.waitForRequest(delivery => delivery.url() ===
        origin + "/api/study/add-new/" + request);
      await page.setViewportSize({ width: 700, height: 650 });
      await lookup;
      receipt.resolve();
      await page.getByText("Added 2 opening moves.").waitFor();
      assert.deepEqual(writes.map(([endpoint]) => endpoint), ["/api/study/add-new"]);
    });
  }],
  ["desktop_board_geometry", async (browser, surface) => {
    if (surface.mobile) return;
    const title = Promise.withResolvers();
    const card = { dataset, attempt: 7, kind: "opening", activity_mode: "opening_line", title: "Opening",
      color: "white", fen: nb4.fen, legal: legal(nb4.fen), result: null,
      opening: { run: 7, revision: 0, phase: "prompt", index: 0, prompts: 1,
        role: "scheduled", assessment: null, feedback: null } };
    await mounted(browser, surface, { card, openingLabel: async route =>
      route.fulfill({ json: await title.promise }) }, async ({ page, writes }) => {
      await button(page, "Reveal answer").waitFor();
      await page.evaluate(() => {
        window.boardFrames = [];
        const sample = () => {
          const { x, y, width, height } = document.querySelector("cg-board").getBoundingClientRect();
          window.boardFrames.push([x, y, width, height, window.scrollY]);
          requestAnimationFrame(sample);
        };
        sample();
      });
      title.resolve("A long repertoire name ".repeat(12).trim());
      await page.getByText(/A long repertoire name/).waitFor();
      const frames = await page.evaluate(async () => {
        await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
        return window.boardFrames;
      });
      for (const frame of frames) {
        assert.ok(frame.every((value, index) => Math.abs(value - frames[0][index]) <= .5),
          JSON.stringify({ before: frames[0], frame }));
      }
      assert.deepEqual(writes, []);
      const pane = page.getByRole("region", { name: "Study details" });
      await pane.evaluate(element => {
        element.querySelector(".study-panel").style.minHeight = "1500px";
      });
      await pane.focus();
      await page.keyboard.press("PageDown");
      await page.waitForFunction(() => document.querySelector(".study-detail").scrollTop > 0);
      const afterScroll = await page.locator("cg-board").evaluate(board => {
        const { x, y, width, height } = board.getBoundingClientRect();
        return [x, y, width, height, window.scrollY];
      });
      assert.deepEqual(afterScroll, frames[0]);
      for (const width of [1000, 761]) {
        await page.setViewportSize({ width, height: 500 });
        await page.waitForFunction(() => {
          const box = document.querySelector("cg-board").getBoundingClientRect();
          const pane = document.querySelector(".study-detail").getBoundingClientRect();
          return box.width > 0 && box.bottom <= innerHeight && box.right <= pane.left;
        });
      }
    });
  }],
  ["drill_promotion_uses_available_layout", async (browser, surface) => {
    const fen = "7k/P7/8/8/8/8/8/7K w - - 0 1";
    await mounted(browser, surface, { card: single(), gets: {
      "/api/openings/repertoires": route => route.fulfill({ json: [
        { id: 12, color: "white", example_line: "Promotion practice" },
      ] }),
    }, posts: {
      "/api/drill/start": (route, intent) => route.fulfill({ json: {
        session_id: intent.session_id, incarnation: 1, revision: 0,
        fen, color: "white", status: "playing",
        legal_moves: ["a7a8q", "a7a8r", "a7a8b", "a7a8n"],
      } }),
    } }, async ({ page, writes }) => {
      if (!surface.mobile) await page.setViewportSize({ width: 761, height: 390 });
      await button(page, "Drill").click();
      await button(page, "Promotion practice (white)").click();
      await button(page, "Show move").and(page.locator(":enabled")).waitFor();
      const boardGeometry = () => page.locator("cg-board").evaluate(board => {
        const { x, y, width, height } = board.getBoundingClientRect();
        return { x, y, width, height, scrollY, documentHeight: document.documentElement.scrollHeight };
      });
      const before = await boardGeometry();
      await move(page, "a7a8");
      const chooser = page.getByRole("group", { name: "Piece to promote to" });
      await chooser.waitFor();
      await button(page, "Cancel").focus();
      if (surface.mobile) {
        const board = await page.locator("cg-board").boundingBox();
        const controls = await chooser.boundingBox();
        assert.ok(board && controls && board.y + board.height <= controls.y);
      } else {
        assert.deepEqual(await boardGeometry(), before);
        assert.equal(await page.getByRole("region", { name: "Repertoire drill details" })
          .getByRole("group", { name: "Piece to promote to" }).count(), 1);
      }
      await page.keyboard.press("Enter");
      await chooser.waitFor({ state: "detached" });
      if (!surface.mobile) assert.deepEqual(await boardGeometry(), before);
      assert.deepEqual(writes.map(([endpoint]) => endpoint), ["/api/drill/start"]);
    });
  }],
  ["desktop_openings_keep_board_controls_in_details", async (browser, surface) => {
    if (surface.mobile) return;
    const fen = "7k/P7/8/8/8/8/8/7K w - - 0 1";
    const line = { dataset, id: 14, revision: 0, name: "Promotion line", color: "white",
      start_at: 0, route: { fen, moves: ["a7a8n"] } };
    await mounted(browser, surface, { card: single(), gets: {
      "/api/openings/repertoires/promotion/white/lines": route => route.fulfill({ json: [line] }),
      "/api/openings/repertoires": route => route.fulfill({ json: [{ id: "promotion", example_line: "Promotion repertoire", color: "white" }] }),
    } }, async ({ page, writes }) => {
      // Some hosts mis-map Playwright WebKit's injected mouse coordinates even on plain HTML.
      // Use native keyboard input for the WebKit focus/layout journey and keep Chromium mouse coverage.
      const activate = control => engine === "webkit" ? control.press("Enter") : control.click();
      const promote = async () => {
        if (engine !== "webkit") {
          await move(page, "a7a8");
          return;
        }
        await page.getByRole("group", { name: "Interactive chessboard" }).focus();
        for (let rank = 1; rank < 7; rank++) await page.keyboard.press("ArrowUp");
        await page.keyboard.press("Enter");
        await page.keyboard.press("ArrowUp");
        await page.keyboard.press("Enter");
      };
      await page.setViewportSize({ width: 761, height: 390 });
      await activate(page.getByRole("navigation", { name: "Main navigation" }).getByRole("button", { name: "Openings" }));
      await activate(button(page, "Browse moves in Promotion repertoire (white)"));
      const savedLine = button(page, "Promotion line");
      const savedEdit = button(page, "Edit line Promotion line");
      await savedLine.focus();
      await page.keyboard.press("Enter");
      assert.ok(await savedLine.evaluate(button => document.activeElement === button),
        "Selecting the first saved line preserves focus");
      await page.keyboard.press("Tab");
      assert.ok(await savedEdit.evaluate(button => document.activeElement === button),
        "Tab continues to the selected line’s Edit button");
      for (const viewport of [{ width: 700, height: 650 }, { width: 761, height: 390 }]) {
        await page.setViewportSize(viewport);
        assert.ok(await savedEdit.evaluate(button => document.activeElement === button),
          "Resizing preserves the focused saved-line control");
      }
      const settleDesktopLayout = () => page.waitForFunction(() => {
        const box = document.querySelector("cg-board")?.getBoundingClientRect();
        return box?.width > 0 && box.bottom <= innerHeight && document.documentElement.scrollHeight === innerHeight;
      });
      const desktopReplayHeading = page.getByRole("region", { name: "Opening details" })
        .getByRole("heading", { name: "Promotion line", exact: true });
      await desktopReplayHeading.waitFor();
      await settleDesktopLayout();
      const boardGeometry = () => page.locator("cg-board").evaluate(board => {
        const { x, y, width, height } = board.getBoundingClientRect();
        return { x, y, width, height, scrollY, documentHeight: document.documentElement.scrollHeight };
      });
      const replayPane = page.getByRole("region", { name: "Opening details" });
      const replay = await boardGeometry();
      const nextMove = replayPane.getByRole("button", { name: "Next move", exact: true });
      await nextMove.focus();
      await page.setViewportSize({ width: 700, height: 650 });
      assert.ok(await page.getByRole("button", { name: "Next move", exact: true })
        .evaluate(button => document.activeElement === button), "Replay retains its focused control in compact layout");
      await page.keyboard.press("Enter");
      await boardMatches(page, position(line.route));
      await page.setViewportSize({ width: 761, height: 390 });
      await desktopReplayHeading.waitFor();
      await settleDesktopLayout();
      assert.deepEqual(await boardGeometry(), replay);
      await replayPane.focus();
      await page.keyboard.press("PageDown");
      await page.waitForFunction(() => document.querySelector(".openings-details").scrollTop > 0);
      assert.deepEqual(await boardGeometry(), replay);

      await activate(replayPane.getByRole("button", { name: "Edit line", exact: true }));
      const editPane = page.getByRole("region", { name: "Line details" });
      const positionPicker = editPane.getByLabel("Board position");
      await positionPicker.focus();
      await page.setViewportSize({ width: 700, height: 650 });
      assert.ok(await positionPicker.evaluate(select => document.activeElement === select));
      await positionPicker.selectOption("0");
      await page.setViewportSize({ width: 761, height: 390 });
      await boardMatches(page, new Chess(fen));
      await editPane.getByRole("heading", { name: line.name, exact: true }).waitFor();
      await settleDesktopLayout();
      const edit = await boardGeometry();
      await promote();
      const chooserIn = pane => pane.getByRole("group", { name: "Piece to promote to" });
      const editCancel = chooserIn(editPane).getByRole("button", { name: "Cancel" });
      await editCancel.focus();
      assert.deepEqual(await boardGeometry(), edit);
      await page.keyboard.press("Enter");
      await chooserIn(editPane).waitFor({ state: "detached" });
      const notation = editPane.getByLabel("Line moves");
      await notation.fill("");
      await notation.pressSequentially("1.a8=");
      assert.equal(await notation.inputValue(), "1.a8=", "An incomplete promotion remains editable");
      assert.ok(await button(page, "Save changes").isDisabled());
      await notation.pressSequentially("Q+");
      assert.equal(await notation.inputValue(), "1.a8=Q+");
      await editPane.getByText("Every saved line that uses this reply will end after a8=Q+.", { exact: true }).waitFor();
      assert.ok(await button(page, "Save changes").isEnabled());
      await activate(editPane.getByRole("button", { name: "Cancel", exact: true }));

      await activate(button(page, "All repertoires"));
      await activate(button(page, "Create a line"));
      await activate(page.getByText("Start from PGN or FEN", { exact: true }));
      await page.getByLabel("Opening PGN or FEN").fill(fen);
      await activate(button(page, "Load position"));
      await boardMatches(page, new Chess(fen));
      await page.locator("cg-board").focus();
      const create = await boardGeometry();
      await promote();
      await chooserIn(replayPane).getByRole("button", { name: "Cancel" }).focus();
      assert.deepEqual(await boardGeometry(), create);
      await page.keyboard.press("Enter");
      await chooserIn(replayPane).waitFor({ state: "detached" });
      assert.deepEqual(writes, []);
    });
  }],
  ["desktop_board_geometry_through_advance", async (browser, surface) => {
    if (surface.mobile) return;
    const successor = { ...single(), attempt: 8, fen: new Chess().fen(), legal: ["e2e4"] };
    const releaseNext = Promise.withResolvers();
    const fixture = { card: single(), posts: {
      "/api/study/answer": route => {
        const result = { ...singleResult(), rating: "Good" };
        fixture.card = single(result);
        return route.fulfill({ json: result });
      },
      "/api/study/next": async route => {
        await releaseNext.promise;
        fixture.card = successor;
        return route.fulfill({ json: successor });
      },
    } };
    await mounted(browser, surface, fixture, async ({ page, writes }) => {
      await button(page, "Reveal answer").and(page.locator(":enabled")).waitFor();
      await page.evaluate(() => {
        window.advanceFrames = [];
        const sample = () => {
          const box = document.querySelector("cg-board")?.getBoundingClientRect();
          window.advanceFrames.push(box ? [box.x, box.y, box.width, box.height, window.scrollY] : null);
          requestAnimationFrame(sample);
        };
        sample();
      });
      const next = page.waitForRequest(request => request.url() === origin + "/api/study/next");
      await move(page, "c2b4");
      await next;
      await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
      releaseNext.resolve();
      await boardMatches(page, new Chess(successor.fen));
      const frames = await page.evaluate(() => window.advanceFrames);
      for (const frame of frames) {
        assert.ok(frame?.every((value, index) => Math.abs(value - frames[0][index]) <= .5),
          JSON.stringify({ before: frames[0], frame }));
      }
      assert.deepEqual(writes, [
        ["/api/study/answer", { dataset, attempt: 7, played: "c2b4" }],
        ["/api/study/next", { dataset, after: 7 }],
      ]);
    });
  }],
  ["opening_guided_correction", async (browser, surface) => {
    const card = { dataset, attempt: 7, kind: "opening", activity_mode: "opening_line", title: "Opening",
      color: "white", fen: nb4.fen, legal: legal(nb4.fen), result: null,
      opening: { run: 7, repertoire_label: "Test repertoire", revision: 0, phase: "prompt", index: 0, prompts: 1,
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
      await page.getByText("You played Ne3 here in your November 24, 2026 game.").waitFor();
      await page.locator('svg.cg-shapes g[cgHash*="c2,e3,red"] line').waitFor({ state: "attached" });
      await page.locator('svg.cg-shapes g[cgHash*="e3,red"] circle').waitFor({ state: "attached" });
      await status(page, "Marked for review").waitFor();
      await page.getByText("Your repertoire move is Nb4.", { exact: true }).waitFor();
      await arrowShows(page, "c2b4");
      await button(page, "Play shown move").waitFor();
      await boardMatches(page, new Chess(nb4.fen));
      await noRetiredControls(page);
      assert.deepEqual(writes, [["/api/study/opening-line", { dataset, run: 7, revision: 0, action: { kind: "reveal" } }]]);
    });
  }],
];

(async () => {
  const singleProcess = Boolean(process.env.TEMPO_QUALIFY_SINGLE_PROCESS);
  const launch = () => browserType.launch({
    executablePath: options["--browser-path"],
    args: singleProcess ? ["--single-process", "--disable-gpu"] : [],
  });
  const shared = singleProcess ? null : await launch();
  let passed = 0;
  try {
    const selected = cases.filter(([name]) => !options["--case"] || name === options["--case"]);
    assert.ok(selected.length, "Unknown --case");
    for (const surface of [{ name: "desktop", mobile: false }, { name: "private-mobile", mobile: true }]) {
      for (const [name, run, viewport] of selected) {
        if (viewport && !surface.mobile) continue;
        const browser = shared ?? await launch();
        try {
          await run(browser, viewport ? { ...surface, viewport } : surface);
          passed += 1;
          console.log(`PASS ${surface.name}: ${name}`);
        } finally {
          if (!shared) await browser.close();
        }
      }
    }
  } finally {
    await shared?.close();
  }
  console.log(`${passed} mounted feedback journeys passed in ${engine} using the built production client.`);
})().catch(error => { console.error(error); process.exitCode = 1; });
