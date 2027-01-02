import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { Chess } from "chess.js";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { installBoardGeometry, playBoardMove } from "./board-fixture.js";

test("mounted Study and manual comparisons lock guesses, recover and correct on each board", async t => {
  const { outputFiles: [bundle] } = await build({
    stdin: { contents: 'export { Study } from "./src/study.jsx"; export { Notifications } from "./src/notifications.jsx"; export { RepertoireConsistency } from "./src/repertoire_consistency.jsx"; export { ContrastExercise, decodeContrast } from "./src/contrast.jsx";',
      resolveDir: fileURLToPath(new URL(".", import.meta.url)) },
    bundle: true, platform: "node", format: "cjs", external: ["react", "react-dom"],
    loader: { ".svg": "dataurl" }, write: false,
  });
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  t.after(installBoardGeometry(window));
  window.HTMLElement.prototype.showModal = function () { this.setAttribute("open", ""); };
  window.HTMLElement.prototype.close = function () { this.removeAttribute("open"); };
  window.matchMedia = () => ({ matches: true });
  const saved = new Map();
  const globals = {
    window, document, HTMLElement: window.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
    getComputedStyle: () => ({ getPropertyValue: () => "" }),
    ResizeObserver: class { observe() {} disconnect() {} },
    localStorage: { getItem: () => null, setItem() {}, removeItem() {} },
    sessionStorage: { getItem: key => saved.get(key) ?? null, setItem: (key, value) => saved.set(key, value),
      removeItem: key => saved.delete(key) },
  };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, globalThis[key]]));
  Object.assign(globalThis, globals);
  const module = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), module, module.exports);
  const { Study, RepertoireConsistency, Notifications, decodeContrast } = module.exports;
  const dataset = "1234567890abcdef1234567890abcdef";
  const root = createRoot(document.querySelector("main"));
  t.after(async () => { await act(async () => root.unmount()); Object.assign(globalThis, previous); });
  const board = i => document.querySelectorAll('[aria-label="Interactive chessboard"]')[i];
  async function until(predicate, reason) {
    for (let i = 0; i < 160 && !predicate(); i++) await act(() => new Promise(resolve => setTimeout(resolve, 10)));
    assert.ok(predicate(), reason + ": " + document.body.textContent);
  }
  async function move(side, uci) {
    await until(() => board(side)?.getAttribute("aria-disabled") === "false", "playable");
    await act(async () => playBoardMove(window, board(side), uci));
  }

  const answers = ["c2c3", "d2d4"];
  const newBoards = () => ["Bc5", "Nf6"].map(reply => {
    const game = new Chess();
    for (const move of ["e4", "e5", "Nf3", "Nc6", "Bc4", reply]) game.move(move);
    return { fen: game.fen(), legal: game.moves({ verbose: true }).map(m => m.lan) };
  });

  // A new tab loads a fresh module and an empty session journal.
  const persistent = new Map();
  globalThis.localStorage = { getItem: key => persistent.get(key) ?? null,
    setItem: (key, value) => persistent.set(key, value) };
  const boardsForResume = newBoards();
  async function present(Component, id) {
    const view = { dataset, contrast: { id, practice: false, revision: 0,
      boards: boardsForResume, phase: "prompt", color: "white" } };
    await act(async () => root.render(createElement(Component, { view })));
    const { palette, set } = board(0).closest(".board-shell").dataset;
    assert.ok(palette && set);
    return [palette, set];
  }
  const random = t.mock.method(Math, "random", () => 0);
  const initial = await present(module.exports.ContrastExercise, 1);
  random.mock.mockImplementation(() => 0.9);
  const pairs = new Set([initial.join("/")]);
  for (let i = 2; i <= 769; i++) pairs.add((await present(module.exports.ContrastExercise, i)).join("/"));
  assert.deepEqual(await present(module.exports.ContrastExercise, 1), initial, "after 768 other exercises");
  await act(async () => root.render(null));
  saved.clear();
  const reopened = { exports: {} };
  new Function("require", "module", "exports", bundle.text)(createRequire(import.meta.url), reopened, reopened.exports);
  assert.deepEqual(await present(reopened.exports.ContrastExercise, 1), initial, "after tab close");
  await act(async () => root.render(null));
  random.mock.restore();
  assert.equal(persistent.size, 0);
  assert.equal(pairs.size, 120, "fixed addresses exercise all combinations");

  // A completed tactic can share either position, even with different clocks.
  for (const match of [0, 1, null]) {
    const boards = newBoards();
    const pair = { id: 8, practice: false, revision: 0, boards, phase: "prompt", color: "white" };
    const view = { dataset, activity_mode: "contrast", contrast: pair };
    const fen = match === null ? new Chess().fen() : boards[match].fen.replace(/\d+ \d+$/, "9 22");
    const answer = answers[match ?? 0];
    const tactic = { dataset, attempt: 19, kind: "tactic", activity_mode: "single_answer", color: "white", fen,
      legal: [answer], result: { rating: "Again", display_move: answer, answers: [answer] } };
    const button = label => [...document.querySelectorAll("button")].find(b => b.textContent === label);
    const note = () => document.querySelector('dialog[aria-label="Position note"]');
    const next = Promise.withResolvers();
    let reads = 0;
    const http = t.mock.method(globalThis, "fetch", async (path, options) => {
      switch (new URL(path, "http://tempo.test").pathname) {
        case "/api/context": return Response.json({ dataset });
        case "/api/study": return Response.json(tactic);
        case "/api/study/notes/19/address": return Response.json({ game: "g", ply: 6 });
        case "/api/study/notes/19":
          reads++;
          return Response.json({ game: "g", ply: 6, revision: 0, text: answer });
        case "/api/study/next": return next.promise;
        case "/api/study/contrast": {
          const { side, movement } = JSON.parse(options.body);
          boards[side].played = movement;
          boards[side].legal = [];
          if (++pair.revision === 2) {
            pair.phase = "correction";
            pair.passed = false;
            boards.forEach((b, i) => Object.assign(b, { answer: answers[i], correct: false, corrected: false }));
          }
          return Response.json(view);
        }
        default: return Response.json(null);
      }
    });
    await act(async () => root.render(createElement(Notifications, null, createElement(Study,
      { key: "note-" + match, sounds: { play() {}, cancel() {} }, playbackDelayMs: 0 }))));
    await until(() => button("Add note"), "confirmed tactic note");
    await act(async () => {
      button("Next card").click();
      if (match === 1) button("Add note").click();
    });
    if (match === 1) assert.ok(note(), "note opened before Next returned");
    await act(async () => next.resolve(Response.json(view)));
    await until(() => board(1), "comparison issued");
    const checkBlind = () => {
      assert.equal(Boolean(button("Last tactic note")), match === null);
      assert.ok(!note(), "matching note editor closed");
      assert.equal(reads, Number(match === 1));
    };
    checkBlind();
    await move(0, answers[1]);
    await until(() => document.body.textContent.includes("Locked"), "locked first guess");
    checkBlind();
    await move(1, answers[0]);
    await until(() => button("Last tactic note"), "available again after joint grading");
    assert.ok(!note(), "matching note editor closed");
    http.mock.restore();
  }

  // Another tab can advance while the note editor covers the old result.
  for (const [trigger, match] of [["peer", 0], ["hide", 1], ["peer", null]]) {
    const boards = newBoards();
    const comparison = { dataset, activity_mode: "contrast",
      contrast: { id: 91, practice: false, revision: 0, boards, phase: "prompt", color: "white" } };
    const fen = match === null ? new Chess().fen() : boards[match].fen.replace(/\d+ \d+$/, "9 22");
    const answer = answers[match ?? 0];
    const earlier = { dataset, attempt: 92, kind: "tactic", activity_mode: "single_answer", color: "white", fen,
      legal: [answer], result: { rating: "Again", display_move: answer, answers: [answer] } };
    const button = label => [...document.querySelectorAll("button")].find(b => b.textContent === label);
    const note = () => document.querySelector('dialog[aria-label="Position note"]');
    const content = () => note()?.querySelector("textarea")?.defaultValue;
    const release = Promise.withResolvers();
    let changed = false, checks = 0, reads = 0;
    const commands = [];
    const http = t.mock.method(globalThis, "fetch", async (path, options) => {
      if (options.method === "POST") commands.push(path);
      switch (new URL(path, "http://tempo.test").pathname) {
        case "/api/context": return Response.json({ dataset });
        case "/api/study":
          if (!changed) return Response.json(earlier);
          checks++;
          await release.promise;
          return Response.json(comparison);
        case "/api/study/notes/92/address":
          if (changed) {
            await release.promise;
            if (match !== null) return Response.json({ code: "opening_answer_withheld" }, { status: 409 });
          }
          return Response.json({ game: "g", ply: 6 });
        case "/api/study/notes/92":
          reads++;
          return Response.json({ game: "g", ply: 6, revision: 0, text: answer });
        default: return Response.json(null);
      }
    });
    await act(async () => root.render(createElement(Notifications, null, createElement(Study,
      { key: "peer-note-" + trigger + match, sounds: { play() {}, cancel() {} }, playbackDelayMs: 0 }))));
    await until(() => button("Add note"), "address confirmed");
    await act(async () => button("Add note").click());
    await until(() => content() === answer, "saved text visible on original result");
    changed = true;
    if (trigger === "peer") {
      const sender = new BroadcastChannel("tempo-opening-disclosure");
      const receiver = new BroadcastChannel("tempo-opening-disclosure");
      try {
        await act(async () => {
          const event = new Promise(resolve => { receiver.onmessage = resolve; });
          sender.postMessage(null);
          await event;
        });
      } finally { sender.close(); receiver.close(); }
    } else {
      document.hidden = true;
      await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    }
    assert.equal(content(), undefined, "conceal note before permission returns on " + trigger);
    if (trigger === "hide") {
      document.hidden = false;
      await act(async () => document.dispatchEvent(new window.Event("visibilitychange")));
    }
    await act(async () => release.resolve());
    await until(() => checks > 0 && board(1), "peer comparison replaces old result");
    if (match !== null) {
      assert.ok(!note(), "matching note closes");
      assert.ok(!button("Last tactic note"));
    } else {
      await until(() => content() === answer, "unrelated editor retained");
    }
    assert.equal(reads, 1, "no second read of private text");
    assert.deepEqual(commands, []);
    await act(async () => root.render(null));
    http.mock.restore();
  }

  for (const mask of [0, 1, 2, 3, 5, 7, 9]) {
    const surrender = mask === 9;
    const cross = mask >= 5;
    const manual = mask === 2 || cross;
    const id = 42; // Scope can vary independently of the numeric address.
    const boards = newBoards();
    const pair = { id, practice: manual, revision: 0, boards, phase: "prompt", color: "white" };
    const repertoire = { id: "italian", color: "white", example_line: "Italian" };
    const address = { basis: { selection: { dataset, repertoire: repertoire.id, color: repertoire.color }, replies: 1, lines: 1 },
      positions: ["a", "b"] };
    let start;
    const crossAddress = { contrast_id: "c".repeat(64), selection: address.basis.selection };
    const view = { dataset, title: mask ? "Old title" : undefined, activity_mode: "contrast", contrast: pair };
    assert.throws(() => decodeContrast({ ...view, contrast: { ...pair, boards: [{ ...boards[0], answer: answers[0] }, boards[1]] } },
      dataset, manual), /incomplete/);
    let hiddenReceipt = null;
    let finished = false, withhold = manual, lost = mask === 0, next = 0;
    const calls = [], unexpected = [], offerReads = [];
    const delayed = Promise.withResolvers();
    const http = t.mock.method(globalThis, "fetch", async (path, options) => {
      switch (new URL(path, "http://tempo.test").pathname) {
        case "/api/context": return Response.json({ dataset });
        case "/api/study": return Response.json(view);
        case "/api/study/next": next++; return Response.json(null);
        case "/api/study/opening-focus": return Response.json({ focus: null });
        case "/api/study/opening-corrections": return Response.json({ state: "unavailable" });
        case "/api/study/counts": return Response.json({ dataset, day: "2026-12-16", reviews: 2, new: 1, captured: 0, games: 0, immediate: 0 });
        case "/api/openings/repertoires": return Response.json([repertoire]);
        case "/api/openings/consistency/disclosure": return Response.json({ dataset, disclosure_basis: "open" });
        case "/api/openings/consistency/scan": return Response.json(cross ? {
          disclosure_basis: "open", positions: 2, matches: 0, pairs: [],
        } : { disclosure_basis: "open", positions: 2, matches: 1, pairs: [
          { address, distance: 4, replies: boards.map(({ fen }, i) => ({ fen, san: i ? "d4" : "c3" })) },
        ] });
        case "/api/openings/consistency/offers":
          offerReads.push({ signal: options.signal, body: JSON.parse(options.body) });
          if (offerReads.length === 1) return delayed.promise;
          if (offerReads.length === 2) return Response.json({}, { status: 503 });
          return Response.json({ available: cross ? [] : [0],
            cross_pairs: cross ? [{ address: crossAddress, other_label: "French" }] : [] });
        case "/api/openings/consistency/routes": return Response.json({ lines: ["Italian", "Two Knights"],
          targets: [{ card: "a", version: "v1" }, { card: "b", version: "v2" }], limited: false });
        case "/api/study/contrast/practice/view":
          assert.deepEqual(JSON.parse(options.body), start);
          return Response.json(view);
        case "/api/study/contrast/practice":
          start ??= JSON.parse(options.body);
          assert.deepEqual(start.address, cross ? crossAddress : address);
          assert.equal(start.dataset, dataset);
          assert.ok(start.request);
          assert.deepEqual(JSON.parse(options.body), start);
          if (hiddenReceipt) return Response.json(hiddenReceipt);
          return Response.json(view);
        case "/api/study/contrast": {
          const command = JSON.parse(options.body);
          calls.push(command);
          assert.equal(command.practice, manual);
          assert.deepEqual(JSON.parse(saved.get("tempo.contrast." + dataset + (manual ? ".practice" : ".study"))), command);
          assert.equal(saved.has("tempo.contrast." + dataset + (manual ? ".study" : ".practice")), false);
          if (lost) { lost = false; throw new TypeError("lost delivery"); }
          assert.equal(command.id, id);
          assert.equal(command.dataset, dataset);
          if (hiddenReceipt) return Response.json(hiddenReceipt);
          assert.equal(command.revision, pair.revision);
          if (command.finish) {
            assert.equal(pair.phase, "complete");
            finished = true;
            return Response.json({ dataset, contrast: null });
          }
          if (withhold && !surrender && command.revision === 1) {
            withhold = false;
            return Response.json({ code: "opening_answer_withheld", error: "Finish active Study." }, { status: 409 });
          }
          if (command.surrender) {
            assert.ok(surrender);
            boards.forEach((b, i) => Object.assign(b, { answer: answers[i], correct: b.played === answers[i], corrected: false, surrendered: !b.played }));
            pair.passed = false;
            pair.phase = "correction";
            pair.revision++;
            hiddenReceipt = { dataset, status: "accepted_again_withheld", id, revision: command.revision };
            throw new TypeError("lost after acceptance");
          }
          const side = boards[command.side];
          if (pair.phase === "prompt") {
            side.played = command.movement;
            side.legal = [];
            if (boards.every(b => b.played)) {
              boards.forEach((b, i) => Object.assign(b, { answer: answers[i], correct: b.played === answers[i], corrected: false, confused: true }));
              pair.passed = boards.every(b => b.correct);
              pair.phase = pair.passed ? "complete" : "correction";
            }
          } else {
            assert.equal(command.movement, side.answer);
            side.corrected = true;
            if (boards.every(b => b.correct || b.corrected)) pair.phase = "complete";
          }
          pair.revision++;
          return Response.json(view);
        }
        default: unexpected.push(path); return Response.json(null);
      }
    });
    const render = (key, overlayOpen = false) => act(async () => root.render(createElement(Notifications, null,
      manual ? createElement(RepertoireConsistency, { key, overlayOpen }) :
        createElement(Study, { key, overlayOpen, sounds: { play() {}, cancel() {} }, playbackDelayMs: 0 }))));
    if (mask === 1) saved.set("tempo.study.lastAnalysis", JSON.stringify({ dataset, kind: "tactic", id: 19 }));
    await render("initial" + mask);
    if (manual) {
      const option = document.querySelector('#repertoire-review-choice option[value="italian/white"]');
      const button = label => [...document.querySelectorAll("button")].find(node => node.textContent === label);
      await act(async () => {
        option.selected = true;
        option.closest("select").dispatchEvent(new window.Event("change", { bubbles: true }));
      });
      await act(async () => button("Scan repertoire").click());
      const assertReport = () => {
        assert.match(document.body.textContent, cross ? /No different replies/ : /Saved reply c3/);
        if (!cross) assert.ok(button("Keep both replies") && !button("Keep both replies").disabled);
        assert.doesNotMatch(document.body.textContent, /Practise this pair|Across repertoires|Obsolete/);
      };
      assertReport();
      assert.equal(offerReads.length, 1);
      assert.deepEqual(offerReads[0].body, { selection: address.basis.selection, addresses: cross ? [] : [address] });
      await act(async () => button("Scan repertoire").click());
      assert.equal(offerReads.length, 1, "an aborted offer still owns the delivery until settlement");
      assert.ok(offerReads[0].signal.aborted);
      assertReport();
      await act(async () => delayed.resolve(Response.json({ available: [0],
        cross_pairs: [{ address: crossAddress, other_label: "Obsolete" }] })));
      assert.equal(offerReads.length, 2, "one replacement starts after the old delivery settles");
      assertReport();
      await act(async () => button("Scan repertoire").click());
      assert.equal(offerReads.length, 3);
      await act(async () => button(cross ? "Practise pair 1 · French" : "Practise this pair").click());
      assert.doesNotMatch(document.body.textContent, /Saved reply|Italian|Two Knights|French/);
    }
    await until(() => board(1), "both comparison boards");
    const look = i => {
      const shell = board(i).closest(".board-shell");
      return [shell.dataset.palette, shell.dataset.set];
    };
    const issuedLook = look(0);
    assert.ok(issuedLook.every(Boolean));
    assert.deepEqual(look(1), issuedLook);
    if (mask === 1) {
      assert.equal(document.querySelectorAll(".contrast .study-analysis-actions button").length, 2);
      assert.ok(document.querySelector(".contrast-positions + .study-analysis-actions"),
        "wrapping analysis controls stay below both boards on phones");
    }
    const first = surrender ? 0 : mask % 2, second = 1 - first;
    const guess = side => answers[mask & (1 << side) ? side : 1 - side];
    await move(first, guess(first));
    if (mask === 0) {
      await until(() => document.body.textContent.includes("Retry comparison"), "lost response");
      await render("retry");
      await until(() => calls.length === 2, "replayed");
      assert.deepEqual(calls[0], calls[1]);
    }
    await until(() => document.body.textContent.includes("Locked"), "first move accepted");
    assert.doesNotMatch(document.body.textContent, /Old title|Changed title/);
    assert.equal(board(first).getAttribute("aria-disabled"), "true");
    assert.doesNotMatch(document.body.textContent, /Correct|Incorrect|Answer:|previously/);
    assert.equal(document.querySelectorAll(".learning-feedback").length, 0);
    view.title = "Changed title";
    await render("resume" + mask);
    await until(() => document.body.textContent.includes("Locked"), "first move restored");
    if (surrender) {
      const giveUp = [...document.querySelectorAll("button")].find(b => b.textContent === "Give up");
      window.confirm = message => { assert.match(message, /miss for this pair/); return false; };
      await act(async () => giveUp.click());
      assert.equal(calls.length, 1);
      window.confirm = () => true;
      await act(async () => giveUp.click());
      assert.equal(calls[1].surrender, true);
      await act(async () => [...document.querySelectorAll("button")].find(b => b.textContent === "Retry comparison").click());
      assert.match(document.body.textContent, /Miss recorded for this pair/);
      assert.equal(saved.has("tempo.contrast." + dataset + ".practice"), false);
      await render("resume withheld receipt");
      await until(() => document.body.textContent.includes("Miss recorded for this pair"), "accepted on resume");
      hiddenReceipt = null;
    } else await move(second, guess(second));
    if (manual) {
      await until(() => document.querySelector('[aria-label="Comparison paused"]'), "withheld");
      assert.equal(board(0), undefined);
      assert.doesNotMatch(document.body.textContent, /Answer:|Correct|previously|Saved reply/);
      await act(async () => [...document.querySelectorAll("button")].find(b => b.textContent === "Refresh comparison").click());
      await until(() => calls.length === 3, "same decision resumed after withheld");
      assert.deepEqual(calls[1], calls[2]);
    }
    await until(() => document.querySelectorAll(".learning-feedback").length === 2, "joint result");
    assert.deepEqual(look(0), issuedLook);
    assert.deepEqual(look(1), issuedLook);
    const proceed = () => [...document.querySelectorAll(".contrast button")].find(b => b.textContent === "Continue");
    if (surrender) assert.match(document.body.textContent, /Given up/);
    else if (!pair.passed) assert.match(document.body.textContent, /your reply in position/);
    for (const i of [0, 1]) if (!(mask & (1 << i))) {
      assert.equal(proceed(), undefined);
      await move(i, answers[i]);
      await until(() => boards[i].corrected, "corrected");
    }
    await until(() => pair.phase === "complete", "pair complete");
    await act(() => new Promise(resolve => setTimeout(resolve, pair.passed ? 1000 : 1600)));
    for (const [i, b] of boards.entries()) if (b.corrected) {
      const expected = new Chess(b.fen);
      expected.move(b.answer);
      assert.equal(board(i).getAttribute("data-fen"), expected.fen(), "retain correction");
    }
    if (mask === 1) assert.equal(document.querySelectorAll(".contrast .study-analysis-actions button").length, 1);
    assert.equal(document.querySelector(".contrast-positions .feedback"), null);
    assert.equal(finished, false, "both verdicts stay visible during feedback");
    assert.equal(next, 0);
    assert.deepEqual([...document.querySelectorAll(".contrast .feedback p")].map(p => p.textContent),
      ["Answer: c3", "Answer: d4"]);
    assert.deepEqual([...document.querySelectorAll(".contrast .controls strong")].map(s => s.textContent),
      boards.map(b => b.correct ? "Correct" : "Corrected"));
    if (pair.passed) {
      assert.ok(!proceed(), "a clean comparison needs no Continue button");
      const key = manual ? "resume" + mask : "completed pair";
      await render(key);
      await until(() => board(1), "completed comparison restored");
      await render(key, true);
      await act(() => new Promise(resolve => setTimeout(resolve, 1600)));
      assert.equal(finished, false, "Capture holds both Daily and on-demand success");
      await render(key);
      await act(() => new Promise(resolve => setTimeout(resolve, 1000)));
      assert.equal(finished, false, "closing Capture restarts the pause");
    } else {
      assert.ok(proceed());
      await act(async () => { proceed().click(); proceed().click(); });
    }
    await until(() => manual ? finished && !document.querySelector(".contrast") : next === 1,
      pair.passed ? "automatic continuation" : "explicit continuation");
    assert.equal(decodeContrast(view, dataset, manual), view);
    for (const practice of [undefined, !manual, "true"]) {
      assert.throws(() => decodeContrast({ ...view, contrast: { ...pair, practice } }, dataset, manual), /incomplete/);
    }
    assert.ok(finished);
    assert.equal(next, manual ? 0 : 1);
    assert.deepEqual(unexpected, []);
    assert.equal(calls.filter(command => command.finish).length, 1);
    http.mock.restore();
  }
});
