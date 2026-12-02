// Run after npm --prefix ui run build with the tools dependencies installed.
const assert = require("node:assert/strict");
const { readFile } = require("node:fs/promises");
const path = require("node:path");
const { chromium } = require("playwright-core");
const { Chess } = require("../ui/node_modules/chess.js");

const root = path.join(__dirname, "../ui/dist");
const cues = ["move-self", "move-opponent", "capture", "check", "castle", "promote", "illegal"];
const mime = { ".html": "text/html", ".js": "text/javascript", ".css": "text/css", ".mp3": "audio/mpeg", ".svg": "image/svg+xml" };
const board = new Chess();
const fen = board.fen();
const legal = () => board.moves({ verbose: true }).map(move => move.lan);
const ordinary = {
  dataset: "audio", attempt: 1, kind: "tactic", activity_mode: "single_answer",
  color: "white", fen, legal: legal(), title: "Tactic", result: null,
};
const puzzle = {
  dataset: ordinary.dataset, play: 1, puzzle: "audio-line", step: 0, mode: "study",
  color: "white", fen, legal: legal(), last_move: null, result: null, solution: null,
};
board.move("e4");
board.move("e5");
const afterReply = { ...puzzle, step: 2, fen: board.fen(), legal: legal(), last_move: "e7e5", before_fen: fen };
board.move("Nf3");
const solved = {
  ...afterReply, step: 3, fen: board.fen(), legal: [], last_move: "g1f3", before_fen: afterReply.fen,
  result: { rating: "Good", repeat: "None", due_day: null }, solution: { fen, moves: ["e2e4", "e7e5", "g1f3"] },
};

async function move(page, from, to) {
  const board = page.locator("cg-board");
  await board.scrollIntoViewIfNeeded();
  const { x, y, width, height } = await board.boundingBox();
  for (const square of [from, to]) {
    await page.mouse.click(x + (square.charCodeAt(0) - 97 + 0.5) * width / 8, y + (8.5 - Number(square[1])) * height / 8);
  }
}

async function heard(page, expected) {
  await page.waitForFunction((count) => window.boardAudio.started.length >= count, expected.length);
  assert.deepEqual(await page.evaluate(() => window.boardAudio.started), expected);
}

async function measureGlide(next) {
  return next.evaluate(button => new Promise(resolve => {
    const start = performance.now();
    let animated = false;
    button.click();
    function inspect() {
      const animating = Boolean(document.querySelector("cg-board piece.anim"));
      animated ||= animating;
      const elapsed = performance.now() - start;
      if ((!animating && (animated || elapsed > 80)) || elapsed > 1500) resolve({ animated, elapsed });
      else requestAnimationFrame(inspect);
    }
    requestAnimationFrame(inspect);
  }));
}

async function qualify() {
  const browser = await chromium.launch({
    executablePath: process.env.TEMPO_QUALIFY_CHROME,
    args: process.argv.includes("--single-process") ? ["--single-process", "--disable-gpu"] : [],
  });
  try {
    const page = await browser.newPage();
    const faults = [];
    page.on("pageerror", error => faults.push(error.message));
    await page.addInitScript(() => {
      const bytes = new WeakMap();
      const clips = new WeakMap();
      const observations = window.boardAudio = { decoded: [], started: [], stopped: [], startTimes: [] };
      window.addEventListener("pointerup", () => { observations.lastInput = performance.now(); }, true);
      const fetchResource = window.fetch;
      window.fetch = async (...args) => {
        const response = await fetchResource(...args);
        const cue = response.url.match(/\/([^/]+)\.mp3$/)?.[1];
        if (cue) {
          const unpack = response.arrayBuffer.bind(response);
          response.arrayBuffer = async () => {
            const buffer = await unpack();
            bytes.set(buffer, cue);
            return buffer;
          };
        }
        return response;
      };
      const decode = AudioContext.prototype.decodeAudioData;
      AudioContext.prototype.decodeAudioData = async function (buffer) {
        const clip = await decode.call(this, buffer);
        const cue = bytes.get(buffer);
        clips.set(clip, cue);
        observations.decoded.push(cue);
        return clip;
      };
      const start = AudioBufferSourceNode.prototype.start;
      AudioBufferSourceNode.prototype.start = function (...args) {
        // Cancellation checks must observe a source that cannot end on its own.
        if (observations.hold) this.loop = true;
        start.apply(this, args);
        observations.started.push(clips.get(this.buffer));
        observations.lastStart = performance.now();
        observations.startTimes.push(observations.lastStart);
      };
      const stop = AudioBufferSourceNode.prototype.stop;
      AudioBufferSourceNode.prototype.stop = function (...args) {
        stop.apply(this, args);
        observations.stopped.push(clips.get(this.buffer));
      };
    });
    let card = ordinary;
    let playbackDelay = 100;
    const playbackSaves = [];
    let cardHeld;
    let correctionReply;
    let answers = 0;
    let responseHeld = Promise.withResolvers();
    await page.route("http://tempo.test/**", async route => {
      const { pathname } = new URL(route.request().url());
      if (pathname === "/api/settings/opening-playback") {
        if (route.request().method() === "POST") {
          const { delay_ms } = route.request().postDataJSON();
          playbackSaves.push(delay_ms);
          playbackDelay = delay_ms;
        }
        return route.fulfill({ json: { delay_ms: playbackDelay } });
      }
      if (pathname === "/api/study") {
        await cardHeld?.promise;
        return route.fulfill({ json: card });
      }
      if (pathname === "/api/study/answer") {
        if (++answers === 1) {
          await responseHeld.promise;
          return route.abort();
        }
        await responseHeld.promise;
        const { played } = route.request().postDataJSON();
        return route.fulfill({ json: { rating: "Good", answers: [played], display_move: played, repeat_after: null } });
      }
      if (pathname === "/api/study/next") return route.fulfill({
        json: { ...ordinary, attempt: 3, fen: afterReply.fen, legal: afterReply.legal },
      });
      if (pathname === "/api/study/opening-line") {
        const intent = route.request().postDataJSON();
        const line = card.opening;
        let view = null;
        if (line.phase === "correction") {
          assert.deepEqual(intent.action, { kind: "play", movement: "e2e4" });
          await correctionReply.promise;
          const final = new Chess(fen);
          final.move("e4");
          view = { ...card, legal: [], fen: final.fen(), opening: { ...line, revision: 2, phase: "complete",
            guide: undefined, feedback: { ...line.feedback, moves: ["e2e4"] } } };
        } else if (intent.action.kind === "replay") view = {
          ...card, fen: afterReply.fen,
          opening: { ...line, revision: 1, phase: "accepted", role: null,
            feedback: { before: fen, moves: ["e2e4", "e7e5"], correct: true, shown: null, rating: null } },
        };
        else if (intent.action.kind === "advance") view = {
          ...card, legal: afterReply.legal,
          opening: { ...line, revision: 2, phase: "prompt", role: "scheduled", index: 1, feedback: null },
        };
        else if (intent.action.kind === "play") view = {
          ...card, fen: solved.fen, legal: [],
          opening: { ...line, revision: 3, phase: "complete", role: null, assessment: 7,
            feedback: { before: afterReply.fen, moves: ["g1f3"], correct: true, shown: null, rating: "Good" } },
        };
        else assert.equal(intent.action.kind, "leave");
        if (view) card = view;
        return route.fulfill({ json: { ...intent, view } });
      }
      if (pathname === "/api/study/puzzle-move") {
        const { step } = route.request().postDataJSON();
        if (step === 0) await responseHeld.promise;
        return route.fulfill({ json: step === 0 ? afterReply : solved });
      }
      if (pathname === "/api/tactics") {
        return route.fulfill({ json: [{ id: "audio-line", name: "Audio replay", route: solved.solution }] });
      }
      if (pathname === "/api/context") return route.fulfill({ json: { dataset: ordinary.dataset } });
      if (pathname === "/api/tactics/plays") return route.fulfill({ json: [] });
      if (pathname === "/api/tactics/packs") {
        return route.fulfill({ json: { dataset: ordinary.dataset, revision: null, themes: [] } });
      }
      if (pathname === "/api/openings/repertoires") {
        return route.fulfill({ json: [{ id: "audio", example_line: "Audio repertoire", color: "white" }] });
      }
      if (pathname === "/api/openings/repertoires/audio/white/lines") {
        return route.fulfill({ json: [{ id: "saved-opening", name: "Saved audio line", color: "white", route: solved.solution }] });
      }
      if (pathname.startsWith("/api/")) return route.fulfill({ json: null });
      const file = pathname === "/" ? "index.html" : pathname.slice(1);
      return route.fulfill({ contentType: mime[path.extname(file)], body: await readFile(path.join(root, file)) });
    });
    const prime = async () => {
      await page.getByRole("heading", { name: "Study" }).click();
      await page.waitForFunction(count => window.boardAudio.decoded.length === count, cues.length);
      assert.deepEqual((await page.evaluate(() => window.boardAudio.decoded)).sort(), [...cues].sort());
    };

    await page.goto("http://tempo.test");
    await prime();
    await page.getByRole("heading", { name: "White to move" }).waitFor();
    await move(page, "e2", "e4");
    await heard(page, ["move-self"]);
    const studyDelay = await page.evaluate(() => window.boardAudio.lastStart - window.boardAudio.lastInput);
    assert.equal(await page.getByText("Good", { exact: true }).count(), 0);
    responseHeld.resolve();
    await page.getByRole("button", { name: "Retry" }).waitFor();
    await page.getByRole("button", { name: "Retry" }).click();
    await page.getByText("Good", { exact: true }).waitFor();
    await heard(page, ["move-self"]);
    assert.equal(answers, 2);

    card = { ...ordinary, activity_mode: "full_line", puzzle };
    responseHeld = Promise.withResolvers();
    await page.reload();
    await prime();
    await page.getByRole("button", { name: "Reveal answer" }).waitFor();
    await move(page, "e2", "e4");
    await heard(page, ["move-self"]);
    const puzzleDelay = await page.evaluate(() => window.boardAudio.lastStart - window.boardAudio.lastInput);
    await page.waitForFunction(() => [...document.querySelectorAll("cg-board piece")]
      .some(piece => piece.cgKey === "e4" && piece.cgPiece === "white pawn"));
    responseHeld.resolve();
    await heard(page, ["move-self", "move-opponent"]);
    await move(page, "g1", "f3");
    await page.getByText("Good", { exact: true }).waitFor();
    await heard(page, ["move-self", "move-opponent", "move-self"]);

    assert.equal(await page.getByRole("button", { name: "Show solution", exact: true }).count(), 0);
    await page.getByRole("button", { name: "Settings" }).click();
    await page.getByRole("checkbox", { name: "Board sounds" }).uncheck();
    assert.equal(await page.evaluate(() => localStorage.getItem("tempo-v2-board-sounds")), "false");
    await page.reload();
    await page.getByRole("button", { name: "Reveal answer" }).waitFor();
    await move(page, "e2", "e4");
    await page.waitForFunction(() => [...document.querySelectorAll("cg-board piece")]
      .some(piece => piece.cgKey === "e5" && piece.cgPiece === "black pawn"));
    assert.deepEqual(await page.evaluate(() => [window.boardAudio.decoded, window.boardAudio.started]), [[], []]);

    // Replay covered context through the same opening controller after priming audio.
    await page.getByRole("button", { name: "Settings" }).click();
    await page.getByRole("checkbox", { name: "Board sounds" }).check();
    card = { ...ordinary, attempt: 2, kind: "opening", activity_mode: "opening_line", legal: [],
      opening: { run: 2, revision: 0, phase: "prompt", role: "replay", index: 0, prompts: 2,
        repertoire_label: "Audio repertoire",
        assessment: null, feedback: null } };
    const glide = page.getByRole("slider", { name: "Piece glide duration" });
    const wait = page.getByRole("slider", { name: "Opening move pause" });
    await glide.press("End");
    await page.evaluate(() => {
      const original = Storage.prototype.setItem;
      Storage.prototype.setItem = function (key, value) {
        if (key === "tempo-v2-piece-glide-ms") {
          Storage.prototype.setItem = original;
          throw new Error("Storage unavailable");
        }
        return original.call(this, key, value);
      };
    });
    const saveGlide = page.getByRole("button", { name: "Save piece glide duration" });
    await saveGlide.click();
    await page.getByText("Piece glide applies in this tab. The browser couldn’t save it.").waitFor();
    await saveGlide.click();
    await wait.press("Home");
    for (let step = 0; step < 8; step++) await wait.press("ArrowRight");
    const pauseSave = page.waitForResponse(response =>
      response.url().endsWith("/api/settings/opening-playback") && response.request().method() === "POST");
    await page.getByRole("button", { name: "Save opening move pause" }).click();
    await pauseSave;
    assert.deepEqual(playbackSaves, [300]);
    cardHeld = Promise.withResolvers();
    await page.reload();
    await prime();
    cardHeld.resolve();
    await heard(page, ["move-self", "move-opponent"]);
    assert.equal(await page.evaluate(() => localStorage.getItem("tempo-v2-piece-glide-ms")), "500");
    const [firstFrame, secondFrame] = await page.evaluate(() => window.boardAudio.startTimes);
    assert.ok(secondFrame - firstFrame >= 775, JSON.stringify({ firstFrame, secondFrame }));
    await page.getByRole("button", { name: "Reveal answer", exact: true }).and(page.locator(":enabled")).waitFor();
    await page.evaluate(() => {
      window.boardAudio.hold = true;
      window.boardAudio.stopped.length = 0;
    });
    await move(page, "g1", "f3");
    await page.getByRole("heading", { name: "White to move" }).waitFor();
    await page.waitForFunction(() => window.boardAudio.stopped.includes("move-self"));

    for (const manual of [true, false]) {
      const run = manual ? 4 : 5;
      correctionReply = Promise.withResolvers();
      card = { ...ordinary, attempt: run, kind: "opening", activity_mode: "opening_line",
        opening: { run, revision: 1, phase: "correction", role: null, index: 0, prompts: 1, guide: "e2e4",
          repertoire_label: "Audio repertoire", assessment: 23,
          feedback: { before: fen, moves: [], correct: false, shown: "e2e4", rating: "Again" } } };
      await page.reload();
      await prime();
      await page.getByText("Your repertoire move is e4.", { exact: true }).waitFor();
      if (manual) await move(page, "e2", "e4");
      else await page.getByRole("button", { name: "Play shown move", exact: true }).click();
      await heard(page, ["move-self"]);
      correctionReply.resolve();
      await page.getByRole("heading", { name: "White to move" }).waitFor();
      await heard(page, ["move-self"]);
    }

    await page.getByRole("button", { name: "Openings", exact: true }).click();
    await page.getByRole("button", { name: "Browse moves in Audio repertoire (white)" }).click();
    const saved = page.getByRole("button", { name: "Saved audio line", exact: true });
    await saved.waitFor();
    await page.getByRole("button", { name: "Add a line", exact: true }).click();
    const earlier = await page.evaluate(() => {
      window.boardAudio.hold = true;
      window.boardAudio.stopped.length = 0;
      return window.boardAudio.started.length;
    });
    await move(page, "e2", "e4");
    await page.waitForFunction(count => window.boardAudio.started.length > count &&
      window.boardAudio.started.at(-1) === "move-self", earlier);
    await saved.click();
    await page.waitForFunction(() => window.boardAudio.stopped.includes("move-self"));

    await page.getByRole("button", { name: "Tactics", exact: true }).click();
    await page.getByText("Puzzle packs have not been imported.", { exact: true }).waitFor();
    await page.getByRole("button", { name: "Puzzle library", exact: true }).click();
    await page.getByRole("button", { name: "Audio replay" }).click();
    // Replay remains a library operation. Finished Study uses immediate feedback.
    const earlierCues = await page.evaluate(() => window.boardAudio.started);
    const next = page.getByRole("button", { name: "Next move", exact: true });
    const glideTime = await measureGlide(next);
    assert.ok(glideTime.animated && glideTime.elapsed >= 440 && glideTime.elapsed < 1400,
      JSON.stringify(glideTime));
    await next.click();
    await next.click();
    await heard(page, [...earlierCues, "move-self", "move-opponent", "move-self"]);
    await page.getByRole("button", { name: "First position" }).click();
    for (const destination of ["Audio replay", "Packs"]) {
      // Wait until the forward ply is committed, then navigate while its
      // recording is still playing.
      await page.evaluate(label => {
        window.boardAudio.stopped.length = 0;
        const afterPly = new MutationObserver(() => {
          if (!document.querySelector("main").textContent.includes("Position 1 of 3")) return;
          afterPly.disconnect();
          [...document.querySelectorAll("button")].find(button => button.textContent === label).click();
        });
        afterPly.observe(document.querySelector("main"), { childList: true, subtree: true, characterData: true });
        document.querySelector('[aria-label="Next move"]').click();
      }, destination);
      await page.waitForFunction(() => window.boardAudio.stopped.includes("move-self"));
    }
    await page.getByRole("button", { name: "Puzzle library", exact: true }).click();
    await page.getByRole("button", { name: "Audio replay" }).click();
    const motionChanged = page.evaluate(() => new Promise(resolve =>
      matchMedia("(prefers-reduced-motion: reduce)").addEventListener("change", () => resolve(), { once: true })));
    await page.emulateMedia({ reducedMotion: "reduce" });
    await motionChanged;
    assert.equal((await measureGlide(next)).animated, false);
    assert.deepEqual(faults, []);
    console.log(`Chromium verified all seven recordings, silent retry, opponent replies, fast replay, opening playback, and saved mute. Drop to Web Audio start: Study ${studyDelay.toFixed(1)} ms, puzzle ${puzzleDelay.toFixed(1)} ms.`);
  } finally {
    await browser.close();
  }
}

qualify().catch(error => { console.error(error); process.exitCode = 1; });
